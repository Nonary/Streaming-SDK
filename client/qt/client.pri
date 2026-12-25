QT += core network
CONFIG += c++17
INCLUDEPATH += $$quote($$PWD/..)
HEADERS += $$PWD/client.h $$PWD/launcherscene.h $$PWD/endpoint.h $$PWD/library.h \
           $$PWD/calibrationbridge.h $$PWD/launcherplugins.h
contains(QT, gui):HEADERS += $$PWD/artwork.h
