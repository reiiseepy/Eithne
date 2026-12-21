#include "builtins.h"

#include <algorithm>
#include <cctype>
#include <cstdlib>
#include <filesystem>
#include <fstream>
#include <iomanip>
#include <iostream>
#include <set>
#include <sstream>
#include <string>
#include <vector>

#include <unistd.h>

#include "executor.h"  // jobs_report()

namespace fs = std::filesystem;

namespace {

const std::set<std::string> kBuiltins = {
    "ls", "pwd", "mkdir", "cat", "cd", "echo",
    "clear", "history", "jobs", "help", "exit",
};

int builtin_ls(const std::vector<std::string>& args) {
    bool show_all = false, long_fmt = false;
    std::string path = ".";
    for (const std::string& a : args) {
        if (a.size() > 1 && a[0] == '-' &&
            a.find_first_not_of("al", 1) == std::string::npos) {
            show_all = show_all || a.find('a') != std::string::npos;
            long_fmt = long_fmt || a.find('l') != std::string::npos;
        } else {
            path = a;
        }
    }

    std::error_code ec;
    if (fs::is_regular_file(path, ec)) {
        std::cout << path << '\n';
        return 0;
    }
    if (!fs::is_directory(path, ec)) {
        std::cerr << "ls-eithne: " << path << ": no such file or directory\n";
        return 1;
    }

    std::vector<std::string> names;
    for (const auto& entry : fs::directory_iterator(path, ec)) {
        std::string name = entry.path().filename().string();
        if (!show_all && !name.empty() && name[0] == '.') continue;
        names.push_back(name);
    }
    std::sort(names.begin(), names.end(),
              [](const std::string& a, const std::string& b) {
                  std::string la = a, lb = b;
                  for (char& c : la) c = std::tolower(static_cast<unsigned char>(c));
                  for (char& c : lb) c = std::tolower(static_cast<unsigned char>(c));
                  return la < lb;
              });

    for (const std::string& name : names) {
        fs::path full = fs::path(path) / name;
        if (long_fmt) {
            std::error_code ec2;
            auto size = fs::file_size(full, ec2);
            std::cout << (fs::is_directory(full, ec2) ? 'd' : '-') << ' '
                      << std::setw(10) << (ec2 ? 0 : size) << "  " << name << '\n';
        } else {
            std::cout << name << (fs::is_directory(full, ec) ? "/" : "") << '\n';
        }
    }
    return 0;
}

int builtin_pwd() {
    std::error_code ec;
    fs::path cwd = fs::current_path(ec);
    std::cout << (ec ? std::string(".") : cwd.string()) << '\n';
    return ec ? 1 : 0;
}

int builtin_mkdir(const std::vector<std::string>& args) {
    bool parents = false;
    std::vector<std::string> dirs;
    for (const std::string& a : args) {
        if (a == "-p") parents = true;
        else dirs.push_back(a);
    }
    if (dirs.empty()) {
        std::cerr << "mkdir-eithne: missing operand\n";
        return 1;
    }
    int code = 0;
    for (const std::string& d : dirs) {
        std::error_code ec;
        bool ok = parents ? fs::create_directories(d, ec)
                          : fs::create_directory(d, ec);
        if (!ok && ec) {
            std::cerr << "mkdir-eithne: " << d << ": " << ec.message() << '\n';
            code = 1;
        } else if (!ok) {
            std::cerr << "mkdir-eithne: " << d << ": already exists\n";
            code = 1;
        }
    }
    return code;
}

int builtin_cat(const std::vector<std::string>& args) {
    if (args.empty()) {
        // Read stdin (pipe / '<' redirection / terminal until Ctrl-D).
        // Use raw read(2) on fd 0, NOT std::cin: after fork(), this child's
        // copy of std::cin still holds input the parent shell buffered for
        // future prompt lines, and draining it would print those lines.
        std::string data;
        char buf[4096];
        ssize_t got;
        while ((got = ::read(STDIN_FILENO, buf, sizeof(buf))) > 0) {
            data.append(buf, static_cast<size_t>(got));
        }
        std::cout << data;
        return 0;
    }
    int code = 0;
    for (const std::string& name : args) {
        std::ifstream in(name, std::ios::binary);
        if (!in) {
            std::cerr << "cat-eithne: " << name << ": no such file or directory\n";
            code = 1;
            continue;
        }
        std::cout << in.rdbuf();
    }
    return code;
}

int builtin_cd(const std::vector<std::string>& args) {
    std::string target = args.empty() ? std::string() : args[0];
    if (target.empty()) {
        const char* home = std::getenv("HOME");
        target = home ? home : "/";
    }
    if (target == "~") {
        const char* home = std::getenv("HOME");
        if (home) target = home;
    }
    std::error_code ec;
    fs::current_path(target, ec);
    if (ec) {
        std::cerr << "cd-eithne: " << target << ": " << ec.message() << '\n';
        return 1;
    }
    return 0;
}

int builtin_echo(const std::vector<std::string>& args) {
    size_t start = 0;
    bool newline = true;
    if (!args.empty() && args[0] == "-n") {
        start = 1;
        newline = false;
    }
    for (size_t i = start; i < args.size(); ++i) {
        if (i > start) std::cout << ' ';
        std::cout << args[i];
    }
    if (newline) std::cout << '\n';
    return 0;
}

int builtin_history(const std::vector<std::string>& history) {
    for (size_t i = 0; i < history.size(); ++i) {
        std::cout << std::setw(4) << (i + 1) << "  " << history[i] << '\n';
    }
    return 0;
}

void print_help() {
    std::cout <<
        "Eithne shell - every command must end with '-eithne'.\n"
        "\n"
        "Built-ins:\n"
        "  ls-eithne [-a] [-l] [dir]     list directory contents\n"
        "  pwd-eithne                     print working directory\n"
        "  mkdir-eithne [-p] <dir>...     create directories\n"
        "  cat-eithne <file>...           print file contents (or piped input)\n"
        "  cd-eithne [dir]                change directory\n"
        "  echo-eithne <text...>          print text\n"
        "  clear-eithne                   clear the screen\n"
        "  history-eithne                 show command history\n"
        "  jobs-eithne                    show background jobs\n"
        "  help-eithne                    this help\n"
        "  exit-eithne                    leave the shell\n"
        "\n"
        "Operators:  | pipe   > collect output to file   >> append   < read from file   & background\n"
        "Examples:   ls-eithne | cat-eithne      echo-eithne hi > out.txt      sleep-eithne 5 &\n"
        "Any other program works too, with the suffix: vim-eithne file.txt\n";
}

}  // namespace

bool is_builtin(const std::string& name) {
    return kBuiltins.count(name) != 0;
}

int run_builtin(const std::string& name, const std::vector<std::string>& args,
                const std::vector<std::string>& history) {
    if (name == "ls") return builtin_ls(args);
    if (name == "pwd") return builtin_pwd();
    if (name == "mkdir") return builtin_mkdir(args);
    if (name == "cat") return builtin_cat(args);
    if (name == "cd") return builtin_cd(args);
    if (name == "echo") return builtin_echo(args);
    if (name == "clear") {
        std::cout << "\033[2J\033[3J\033[H";
        return 0;
    }
    if (name == "history") return builtin_history(history);
    if (name == "jobs") {
        std::cout << jobs_report();
        return 0;
    }
    if (name == "help") {
        print_help();
        return 0;
    }
    if (name == "exit") return 0;  // handled by main before execution
    std::cerr << "eithne: unknown builtin '" << name << "'\n";
    return 127;
}
