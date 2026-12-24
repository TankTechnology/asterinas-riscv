# SPDX-License-Identifier: MPL-2.0
cmake_minimum_required(VERSION 3.20)
project(native_tools LANGUAGES C CXX)
enable_testing()
add_library(answer STATIC answer.c)
add_executable(demo main.cpp)
target_link_libraries(demo PRIVATE answer)
add_test(NAME native_c_abi COMMAND demo)
