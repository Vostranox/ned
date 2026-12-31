# Bracket arguments and comments, quoted arguments with escapes and references: CMake's constructs.
cmake_minimum_required(VERSION 3.20)
project(demo LANGUAGES CXX) # a trailing comment with "quotes" and an apostrophe's
set(MESSAGE "say \"hi\" to ${USER}\n")
set(PATTERN [[a # not a comment, "not a string"]])
set(LEVELS [=[ ]] still inside ]=])
#[[ A bracket comment
    over lines, with "quotes" and set(x) inside ]]
#[==[ another ]] one ]==]
if(NOT DEFINED CACHE_DIR)
  message(STATUS "cache: ${CACHE_DIR}" ; "tail")
endif()
add_executable(demo main.cpp "with space.cpp")
