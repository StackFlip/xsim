cmake_minimum_required(VERSION 3.20)
project(mldr_arm64_jit LANGUAGES C CXX ASM)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

# Clean-room Dynarmic checkout resolution via CMake cache variable or env var (zero hardcoded lab paths).
if (NOT DEFINED XSIM_DYNARMIC_SRC_DIR OR XSIM_DYNARMIC_SRC_DIR STREQUAL "")
    if (DEFINED ENV{XSIM_DYNARMIC_SRC_DIR} AND NOT "$ENV{XSIM_DYNARMIC_SRC_DIR}" STREQUAL "")
        set(XSIM_DYNARMIC_SRC_DIR "$ENV{XSIM_DYNARMIC_SRC_DIR}" CACHE PATH "Path to patched azahar-emu/dynarmic source tree")
    else()
        message(FATAL_ERROR "Set -DXSIM_DYNARMIC_SRC_DIR=<path> or XSIM_DYNARMIC_SRC_DIR env var pointing to clean-room dynarmic@a4660158")
    endif()
endif()

if (NOT EXISTS "${XSIM_DYNARMIC_SRC_DIR}/CMakeLists.txt")
    message(FATAL_ERROR "Invalid XSIM_DYNARMIC_SRC_DIR: ${XSIM_DYNARMIC_SRC_DIR}/CMakeLists.txt missing")
endif()

# Prefer system Boost if installed; fall back to clean-room C++20 compat shim cleanly.
find_package(Boost 1.57 QUIET)
if (NOT Boost_FOUND)
    set(XSIM_ARM64_JIT_COMPAT_DIR "${CMAKE_CURRENT_SOURCE_DIR}/compat")
    list(PREPEND CMAKE_MODULE_PATH "${CMAKE_CURRENT_SOURCE_DIR}/cmake")
endif()

set(DYNARMIC_FRONTENDS "A64" CACHE STRING "Build only A64 frontend" FORCE)
set(DYNARMIC_TESTS OFF CACHE BOOL "Disable dynarmic internal test build" FORCE)
set(DYNARMIC_USE_BUNDLED_EXTERNALS ON CACHE BOOL "Use bundled mcl/fmt/xbyak/robin-map/zydis" FORCE)
set(DYNARMIC_WARNINGS_AS_ERRORS OFF CACHE BOOL "Keep host compiler compatibility" FORCE)
set(DYNARMIC_USE_PRECOMPILED_HEADERS OFF CACHE BOOL "Avoid PCH issues across targets" FORCE)

add_subdirectory("${XSIM_DYNARMIC_SRC_DIR}" dynarmic_build EXCLUDE_FROM_ALL)

add_library(mldr_arm64_jit STATIC
    src/aot_cache.cpp
    src/cold_interpreter.cpp
    src/elf_loader.cpp
    src/jit_runtime.cpp
)

target_include_directories(mldr_arm64_jit PUBLIC
    "${CMAKE_CURRENT_SOURCE_DIR}/include"
)

target_link_libraries(mldr_arm64_jit PUBLIC
    dynarmic
    merry::mcl
)

target_compile_options(mldr_arm64_jit PRIVATE
    -Wall
    -Wextra
    -Wpedantic
)

add_executable(mldr-arm64-jit
    src/mldr_jit_cli.cpp
)

target_link_libraries(mldr-arm64-jit PRIVATE
    mldr_arm64_jit
)

target_compile_options(mldr-arm64-jit PRIVATE
    -Wall
    -Wextra
    -Wpedantic
)

enable_testing()
add_executable(mldr_arm64_jit_unit_tests
    tests/unit_tests.cpp
)
target_link_libraries(mldr_arm64_jit_unit_tests PRIVATE
    mldr_arm64_jit
)
add_test(NAME mldr_arm64_jit_unit_tests COMMAND mldr_arm64_jit_unit_tests)
