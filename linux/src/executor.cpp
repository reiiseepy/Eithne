#include "executor.h"

#include <array>
#include <cstdio>
#include <iostream>
#include <string>
#include <utility>
#include <vector>

#include <fcntl.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

#include "builtins.h"

namespace {

// Background jobs: (pid, label). Only the parent shell process owns the
// real entries; forked children inherit a copy they never wait on.
std::vector<std::pair<pid_t, std::string>> g_jobs;

std::string join_tokens(const std::vector<std::string>& tokens) {
    std::string out;
    for (size_t i = 0; i < tokens.size(); ++i) {
        if (i) out += ' ';
        out += tokens[i];
    }
    return out;
}

void child_die(const std::string& message, int code) {
    std::fprintf(stderr, "eithne: %s\n", message.c_str());
    std::fflush(stderr);
    _Exit(code);
}

}  // namespace

void reap_background_jobs() {
    for (auto it = g_jobs.begin(); it != g_jobs.end();) {
        int status = 0;
        pid_t done = waitpid(it->first, &status, WNOHANG);
        if (done == it->first) {
            int code = WIFEXITED(status) ? WEXITSTATUS(status) : -1;
            std::cout << "[done] " << it->second << " (exit code " << code << ")\n";
            it = g_jobs.erase(it);
        } else if (done < 0) {
            it = g_jobs.erase(it);  // already reaped / not our child anymore
        } else {
            ++it;
        }
    }
}

std::string jobs_report() {
    reap_background_jobs();
    if (g_jobs.empty()) return "(no background jobs)\n";
    std::string out;
    for (const auto& job : g_jobs) {
        out += "[" + std::to_string(job.first) + "] " + job.second + "\n";
    }
    return out;
}

int execute_pipeline(const Pipeline& cmd, const std::vector<std::string>& history) {
    if (cmd.stages.empty()) return 0;

    // Lone built-in, foreground, no redirection: run in-process so that
    // `cd-eithne` changes the shell's own directory.
    if (cmd.stages.size() == 1 && !cmd.background && cmd.input_file.empty() &&
        cmd.output_file.empty() && is_builtin(cmd.stages[0][0])) {
        const std::string& name = cmd.stages[0][0];
        std::vector<std::string> args(cmd.stages[0].begin() + 1, cmd.stages[0].end());
        return run_builtin(name, args, history);
    }

    const size_t n = cmd.stages.size();

    // One pipe between each pair of neighbouring stages.
    std::vector<std::array<int, 2>> pipes;
    for (size_t i = 0; i + 1 < n; ++i) {
        std::array<int, 2> fds{-1, -1};
        if (pipe(fds.data()) != 0) {
            perror("eithne: pipe");
            for (const auto& p : pipes) {
                close(p[0]);
                close(p[1]);
            }
            return 1;
        }
        pipes.push_back(fds);
    }

    // Copy-on-write means the children see the same Pipeline/history data.
    std::cout.flush();
    std::cerr.flush();

    std::vector<pid_t> pids;
    for (size_t i = 0; i < n; ++i) {
        pid_t pid = fork();
        if (pid < 0) {
            perror("eithne: fork");
            break;
        }
        if (pid == 0) {
            // ---- child: wire stdin/stdout, then run or exec ----
            if (i > 0) dup2(pipes[i - 1][0], STDIN_FILENO);
            if (i + 1 < n) dup2(pipes[i][1], STDOUT_FILENO);
            for (const auto& p : pipes) {
                close(p[0]);
                close(p[1]);
            }
            if (i == 0 && !cmd.input_file.empty()) {
                int fd = open(cmd.input_file.c_str(), O_RDONLY);
                if (fd < 0) child_die(cmd.input_file + ": cannot open for reading", 127);
                dup2(fd, STDIN_FILENO);
                close(fd);
            }
            if (i + 1 == n && !cmd.output_file.empty()) {
                int flags = O_WRONLY | O_CREAT | (cmd.append_output ? O_APPEND : O_TRUNC);
                int fd = open(cmd.output_file.c_str(), flags, 0666);
                if (fd < 0) child_die(cmd.output_file + ": cannot open for writing", 127);
                dup2(fd, STDOUT_FILENO);
                close(fd);
            }

            const std::vector<std::string>& tokens = cmd.stages[i];
            const std::string& name = tokens[0];
            std::vector<std::string> args(tokens.begin() + 1, tokens.end());

            if (is_builtin(name)) {
                int code = run_builtin(name, args, history);
                std::cout.flush();
                std::cerr.flush();
                _Exit(code);
            }

            std::vector<char*> argv;
            for (const std::string& t : tokens) {
                argv.push_back(const_cast<char*>(t.c_str()));
            }
            argv.push_back(nullptr);
            execvp(argv[0], argv.data());
            child_die("'" + name + "-eithne': unknown command", 127);
        }
        pids.push_back(pid);
    }

    for (const auto& p : pipes) {
        close(p[0]);
        close(p[1]);
    }

    if (cmd.background) {
        for (pid_t pid : pids) {
            g_jobs.emplace_back(pid, join_tokens(cmd.stages[0]));
            std::cout << "[background] pid " << pid << ": " << join_tokens(cmd.stages[0]) << '\n';
        }
        return 0;
    }

    int last_code = 0;
    for (pid_t pid : pids) {
        int status = 0;
        if (waitpid(pid, &status, 0) == pid) {
            if (WIFEXITED(status)) last_code = WEXITSTATUS(status);
            else if (WIFSIGNALED(status)) last_code = 128 + WTERMSIG(status);
        }
    }
    return last_code;
}
