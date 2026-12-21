// Eithne - a personalized command-line shell for Linux (C++ version).
//
// Assignment rule: every command must end with "-eithne" (e.g. ls-eithne).
// Commands with a wrong or missing suffix are rejected and never executed.
//
// Usage:
//   ./eithne-shell            interactive shell
//   ./eithne-shell demo.txt   mini-scripting: run commands from a file
//
// Process model: external commands run via fork() + execvp(); pipes and
// redirection are wired with pipe()/dup2() in the children; '&' forks
// without waiting. See parser.cpp / executor.cpp / builtins.cpp.

#include <filesystem>
#include <fstream>
#include <iostream>
#include <string>
#include <vector>

#include "executor.h"
#include "parser.h"

namespace {

std::string trim(const std::string& s) {
    size_t a = s.find_first_not_of(" \t\r\n");
    if (a == std::string::npos) return "";
    size_t b = s.find_last_not_of(" \t\r\n");
    return s.substr(a, b - a + 1);
}

// Execute one line. Returns false only for `exit-eithne` (leave the shell).
bool execute_one_line(const std::string& raw_line, std::vector<std::string>& history) {
    std::string line = trim(raw_line);
    if (line.empty() || line[0] == '#') return true;

    history.push_back(line);  // before running, so history-eithne lists itself

    Pipeline cmd;
    std::string error;
    if (!parse_line(line, cmd, error)) {
        std::cerr << "eithne: " << error << '\n';
        return true;
    }
    if (cmd.empty) return true;

    if (cmd.stages.size() == 1 && cmd.stages[0][0] == "exit") return false;

    execute_pipeline(cmd, history);
    return true;
}

std::string prompt() {
    std::error_code ec;
    std::filesystem::path cwd = std::filesystem::current_path(ec);
    return "eithne:" + (ec ? std::string(".") : cwd.string()) + "> ";
}

}  // namespace

int main(int argc, char* argv[]) {
    std::vector<std::string> history;

    if (argc > 1 && std::string(argv[1]) == "--help") {
        std::cout << "Usage: eithne-shell [script-file]\n"
                     "Every command must end with '-eithne', e.g. ls-eithne.\n";
        return 0;
    }

    if (argc > 1) {  // mini-scripting: run commands from a file
        std::ifstream in(argv[1]);
        if (!in) {
            std::cerr << "eithne: cannot open script '" << argv[1] << "'\n";
            return 2;
        }
        std::string line;
        while (std::getline(in, line)) {
            std::string shown = trim(line);
            if (shown.empty() || shown[0] == '#') continue;
            std::cout << prompt() << shown << '\n';
            reap_background_jobs();
            if (!execute_one_line(shown, history)) break;
        }
        return 0;
    }

    std::cout << "Eithne shell - type 'help-eithne' for commands, "
                 "'exit-eithne' to quit.\n";
    std::string line;
    while (true) {
        reap_background_jobs();
        std::cout << prompt() << std::flush;
        if (!std::getline(std::cin, line)) break;  // EOF (Ctrl-D)
        if (!execute_one_line(line, history)) break;
    }
    return 0;
}
