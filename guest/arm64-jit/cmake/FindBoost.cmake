# Clean-room fallback FindBoost module for environments without libboost-dev.
# Only reached when system find_package(Boost QUIET) was not satisfied.
# SPDX-License-Identifier: 0BSD

if (NOT TARGET Boost::boost)
    add_library(Boost::boost INTERFACE IMPORTED)
    set_target_properties(Boost::boost PROPERTIES
        INTERFACE_INCLUDE_DIRECTORIES "${XSIM_ARM64_JIT_COMPAT_DIR}"
    )
endif()

set(Boost_FOUND TRUE)
set(Boost_VERSION "1.83.0")
set(Boost_INCLUDE_DIRS "${XSIM_ARM64_JIT_COMPAT_DIR}")
