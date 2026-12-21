# Eithne shell (Linux/C++).  Usage:  make && ./eithne-shell
CXX      ?= g++
CXXFLAGS ?= -std=c++17 -Wall -Wextra -O2

SRC := src/main.cpp src/parser.cpp src/builtins.cpp src/executor.cpp
HDR := src/parser.h src/builtins.h src/executor.h

eithne-shell: $(SRC) $(HDR)
	$(CXX) $(CXXFLAGS) -o $@ $(SRC)

clean:
	rm -f eithne-shell

.PHONY: clean
