# Resolve the actual ABI dependencies (notably libfuse3.so.3 vs .4) after staging.
file(GLOB_RECURSE candidates "${SPDK_PKG_DIR}/opt/spdk/bin/*" "${SPDK_PKG_DIR}/opt/spdk/lib/*.so*")
foreach(path IN LISTS candidates)
    if(NOT IS_SYMLINK "${path}")
        # Skip bundled Python tools and linker scripts named like shared libraries.
        file(READ "${path}" magic LIMIT 4 HEX)
        if(magic STREQUAL "7f454c46")
            list(APPEND binaries "${path}")
        endif()
    endif()
endforeach()

# dpkg-shlibdeps needs a source control file and must find bundled libraries first.
file(WRITE "spdk-deps/debian/control" "Source: spdk\n\nPackage: spdk\nArchitecture: amd64\n")
execute_process(
    COMMAND dpkg-shlibdeps -O --warnings=0 -S${SPDK_PKG_DIR} -l/opt/spdk/lib ${binaries}
    WORKING_DIRECTORY "${CMAKE_CURRENT_BINARY_DIR}/spdk-deps"
    OUTPUT_VARIABLE deps
    OUTPUT_STRIP_TRAILING_WHITESPACE
    COMMAND_ERROR_IS_FATAL ANY
)
if(NOT deps MATCHES "^shlibs:Depends=(.+)$")
    message(FATAL_ERROR "Unexpected dpkg-shlibdeps output: ${deps}")
endif()
set(SPDK_DEPENDS "${CMAKE_MATCH_1}")
configure_file("${CMAKE_CURRENT_LIST_DIR}/pkg/control.in" "${SPDK_PKG_DIR}/DEBIAN/control" @ONLY)
