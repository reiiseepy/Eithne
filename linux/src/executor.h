#pragma once

#include <string>
#include <vector>

#include "parser.h"

// Execute a parsed line. Built-ins in a pipeline and external commands are
// run in forked children (so pipes/redirection work uniformly); a lone
// built-in with no redirection runs in-process so `cd-eithne` persists.
// Background lines ('&') are forked but not waited for.
// Returns the exit code of the last pipeline stage.
int execute_pipeline(const Pipeline& cmd, const std::vector<std::string>& history);

// Reap finished background jobs without blocking; prints a [done] notice.
void reap_background_jobs();

// Human-readable list of running background jobs (for `jobs-eithne`).
std::string jobs_report();
