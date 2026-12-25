QT += core gui testlib
CONFIG += console testcase
macx:CONFIG -= app_bundle
include(../client.pri)
SOURCES += test_adapter.cpp
