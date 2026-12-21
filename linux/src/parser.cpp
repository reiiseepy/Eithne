#include "parser.h"

#include <algorithm>
#include <cctype>

namespace {

const char* kSuffix = "-eithne";

// Remove "-eithne" from a command word. Returns false if the suffix is
// missing/wrong (including a bare "-eithne" with no command before it).
bool strip_suffix(const std::string& word, std::string& base) {
    std::string suffix = kSuffix;
    if (word.size() <= suffix.size()) return false;
    std::string tail = word.substr(word.size() - suffix.size());
    std::transform(tail.begin(), tail.end(), tail.begin(),
                   [](unsigned char c) { return std::tolower(c); });
    if (tail != suffix) return false;
    base = word.substr(0, word.size() - suffix.size());
    if (base.empty() || base.back() == '-') return false;
    std::transform(base.begin(), base.end(), base.begin(),
                   [](unsigned char c) { return std::tolower(c); });
    return true;
}

struct Token {
    enum Kind { WORD, PIPE, GT, GTGT, LT, AMP } kind;
    std::string text;
};

// Split a line into tokens. Quotes group words ("my file.txt" is one WORD,
// operators inside quotes are literal). Operators may be attached to words:
// ">out.txt", "ls-eithne|cat-eithne".
bool tokenize(const std::string& line, std::vector<Token>& tokens, std::string& error) {
    size_t i = 0;
    const size_t n = line.size();
    auto is_op = [](char c) { return c == '|' || c == '>' || c == '<' || c == '&'; };

    while (i < n) {
        char ch = line[i];
        if (std::isspace(static_cast<unsigned char>(ch))) {
            ++i;
        } else if (ch == '|') {
            tokens.push_back({Token::PIPE, "|"});
            ++i;
        } else if (ch == '>') {
            if (i + 1 < n && line[i + 1] == '>') {
                tokens.push_back({Token::GTGT, ">>"});
                i += 2;
            } else {
                tokens.push_back({Token::GT, ">"});
                ++i;
            }
        } else if (ch == '<') {
            tokens.push_back({Token::LT, "<"});
            ++i;
        } else if (ch == '&') {
            tokens.push_back({Token::AMP, "&"});
            ++i;
        } else {
            std::string word;
            while (i < n && !std::isspace(static_cast<unsigned char>(line[i])) && !is_op(line[i])) {
                if (line[i] == '"' || line[i] == '\'') {
                    char quote = line[i++];
                    size_t start = i;
                    bool closed = false;
                    while (i < n) {
                        if (quote == '"' && line[i] == '\\' && i + 1 < n && line[i + 1] == '"') {
                            word += line.substr(start, i - start) + '"';
                            i += 2;
                            start = i;
                        } else if (line[i] == quote) {
                            closed = true;
                            break;
                        } else {
                            ++i;
                        }
                    }
                    if (!closed) {
                        error = "unterminated quote";
                        return false;
                    }
                    word += line.substr(start, i - start);
                    ++i;  // skip closing quote
                } else {
                    word += line[i++];
                }
            }
            tokens.push_back({Token::WORD, word});
        }
    }
    return true;
}

}  // namespace

bool parse_line(const std::string& line, Pipeline& out, std::string& error) {
    out = Pipeline{};

    std::vector<Token> tokens;
    if (!tokenize(line, tokens, error)) return false;
    if (tokens.empty()) return true;  // blank line: out.empty stays true

    std::vector<std::vector<std::string>> raw_stages;
    std::vector<std::string> current;
    enum Redirect { NONE, IN, OUT, APPEND } redirect_for = NONE;

    for (const Token& tok : tokens) {
        if (redirect_for != NONE) {
            if (tok.kind != Token::WORD) {
                error = "expected a filename after the redirection operator";
                return false;
            }
            if (redirect_for == IN) {
                out.input_file = tok.text;
            } else {
                out.output_file = tok.text;
                out.append_output = (redirect_for == APPEND);
            }
            redirect_for = NONE;
            continue;
        }
        if (out.background) {
            error = "'&' (background) must be at the end of the line";
            return false;
        }
        switch (tok.kind) {
            case Token::PIPE:
                raw_stages.push_back(current);
                current.clear();
                break;
            case Token::GT:    redirect_for = OUT;    break;
            case Token::GTGT:  redirect_for = APPEND; break;
            case Token::LT:    redirect_for = IN;     break;
            case Token::AMP:   out.background = true; break;
            case Token::WORD:  current.push_back(tok.text); break;
        }
    }
    if (redirect_for != NONE) {
        error = "expected a filename after the redirection operator";
        return false;
    }
    raw_stages.push_back(current);

    // Validate the suffix on every stage BEFORE anything runs.
    for (const auto& stage : raw_stages) {
        if (stage.empty()) {
            error = "empty command in pipeline";
            return false;
        }
        std::string base;
        if (!strip_suffix(stage[0], base)) {
            std::string guess = stage[0].substr(0, stage[0].find('-'));
            error = "'" + stage[0] + "' rejected: every command must end in '-eithne' " +
                    "(try '" + guess + "-eithne')";
            return false;
        }
        std::vector<std::string> stripped{base};
        stripped.insert(stripped.end(), stage.begin() + 1, stage.end());
        out.stages.push_back(stripped);
    }
    out.empty = false;
    return true;
}
