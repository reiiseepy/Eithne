#pragma once

#include <string>
#include <vector>

// Built-ins run inside the shell process itself (no fork/exec needed),
// which is what lets `cd-eithne` affect later commands.
// `name` is the suffix-stripped, lower-cased command.
// Returns the command's exit code.

bool is_builtin(const std::string& name);
int run_builtin(const std::string& name, const std::vector<std::string>& args,
                const std::vector<std::string>& history);
