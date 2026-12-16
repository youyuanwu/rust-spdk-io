set(SPDK_PKG_DIR ${CMAKE_CURRENT_BINARY_DIR}/spdk-pkg)
set(SPDK_PKG_TEMPLATES_DIR ${CMAKE_CURRENT_LIST_DIR}/pkg)

configure_file(${SPDK_PKG_TEMPLATES_DIR}/control.in spdk-control.txt @ONLY)

if(SPDK_WITH_OCF)
    # SPDK lists spdk_ocfenv in spdk_bdev_modules.pc, but its install target is empty.
    execute_process(
        COMMAND ${spdk_SOURCE_DIR}/scripts/pc.sh /opt/spdk /opt/spdk/lib ocfenv
                ${SPDK_VERSION} "spdk_env_dpdk spdk_log spdk_util" ""
        OUTPUT_FILE ${CMAKE_CURRENT_BINARY_DIR}/spdk_ocfenv.pc
        COMMAND_ERROR_IS_FATAL ANY
    )
    set(OCF_INSTALL_COMMANDS
        COMMAND ${CMAKE_COMMAND} -E copy ${spdk_SOURCE_DIR}/build/lib/libspdk_ocfenv.a ${SPDK_PKG_DIR}/opt/spdk/lib/
        COMMAND ${CMAKE_COMMAND} -E copy ${CMAKE_CURRENT_BINARY_DIR}/spdk_ocfenv.pc ${SPDK_PKG_DIR}/opt/spdk/lib/pkgconfig/
    )
endif()

add_custom_target(spdk_deb
    COMMAND ${CMAKE_COMMAND} -E remove_directory ${SPDK_PKG_DIR}
    # Stage all configured native components, without running the SPDK Python installer.
    COMMAND $(MAKE) -C ${spdk_SOURCE_DIR} --assume-old=python DESTDIR=${SPDK_PKG_DIR} install
    ${OCF_INSTALL_COMMANDS}
    COMMAND install -d -m 755 ${SPDK_PKG_DIR}/DEBIAN
    COMMAND install -m 644 spdk-control.txt ${SPDK_PKG_DIR}/DEBIAN/control
    COMMAND install -m 755 ${SPDK_PKG_TEMPLATES_DIR}/postinst ${SPDK_PKG_TEMPLATES_DIR}/postrm ${SPDK_PKG_DIR}/DEBIAN/
    COMMAND install -Dm 644 ${SPDK_PKG_TEMPLATES_DIR}/spdk.conf ${SPDK_PKG_DIR}/etc/ld.so.conf.d/spdk.conf
    COMMAND install -Dm 644 ${SPDK_PKG_TEMPLATES_DIR}/spdk.sh ${SPDK_PKG_DIR}/etc/profile.d/spdk.sh
    COMMAND dpkg-deb --root-owner-group --build ${SPDK_PKG_DIR} spdk_${SPDK_VERSION}_amd64.deb
    WORKING_DIRECTORY ${CMAKE_CURRENT_BINARY_DIR}
    COMMENT "Creating SPDK .deb package (staged, no system install)"
    DEPENDS build_spdk
)
