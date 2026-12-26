# Builds Darling and apfs-fuse for ARM64 Linux on another architecture.
#
# The target is in the language flags instead of CMAKE_<LANG>_COMPILER_TARGET: Darling replaces
# `--target` in the flags with a Darwin triple for its Mach-O part, and would keep the variable.
set(CMAKE_SYSTEM_NAME Linux)
set(CMAKE_SYSTEM_PROCESSOR aarch64)
set(CMAKE_LIBRARY_ARCHITECTURE aarch64-linux-gnu)
if(NOT CMAKE_C_COMPILER)
	set(CMAKE_C_COMPILER clang-21)
endif()
if(NOT CMAKE_CXX_COMPILER)
	set(CMAKE_CXX_COMPILER clang++-21)
endif()
foreach(lang C CXX ASM)
	set(CMAKE_${lang}_FLAGS_INIT "--target=aarch64-linux-gnu")
endforeach()
foreach(tool AR RANLIB STRIP OBJCOPY)
	string(TOLOWER ${tool} name)
	set(CMAKE_${tool} /usr/bin/aarch64-linux-gnu-${name} CACHE FILEPATH "")
endforeach()
