QT += core network
CONFIG += c++17
INCLUDEPATH += $$quote($$PWD/..)
HEADERS += $$PWD/discovery.h
!isEmpty(MDNS_PREFIX) {
    INCLUDEPATH += $$quote($$MDNS_PREFIX/include) $$quote($$MDNS_PREFIX/include/qmdnsengine)
    LIBS += $$quote($$MDNS_PREFIX/lib/libqmdnsengine.a)
} else {
    isEmpty(MDNS):error(Set MDNS_PREFIX to the installed qmdnsengine prefix or MDNS to its source tree)
    INCLUDEPATH += $$quote($$MDNS/qmdnsengine/src/include) $$quote($$MDNS)
    isEmpty(MDNS_LIB):MDNS_LIB = $$MDNS/release/qmdnsengine.lib
    LIBS += $$quote($$MDNS_LIB)
}
