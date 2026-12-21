#pragma once

#include <string>
#include <vector>

// One parsed command line: a pipeline of command stages plus the
// operators that apply to the whole line.
struct Pipeline {
    // Each stage is {command, args...} with the "-eithne" suffix already
    // stripped (and the command lower-cased).
    std::vector<std::vector<std::string>> stages;
    std::string input_file;   // from '<', empty = none
    std::string output_file;  // from '>' or '>>', empty = none
    bool append_output = false;
    bool background = false;  // trailing '&'
    bool empty = true;        // blank line / comment
};

// Tokenize + parse one line. On failure returns false and fills `error`.
// This also validates the name suffix on EVERY pipeline stage, so a bad
// line is rejected before anything is executed.
bool parse_line(const std::string& line, Pipeline& out, std::string& error);
