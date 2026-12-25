#include <qt/artwork.h>
#include <qt/client.h>
#include <qt/launcherscene.h>
#include <qt/paddevices.h>
#include <QLibraryInfo>
#include <QStandardPaths>
#include <QSignalSpy>
#include <QTemporaryDir>
#include <QtTest>
#include <cstdio>
#include <type_traits>

using StreamingQt::ClientBridge;

class AdapterTest : public QObject {
  Q_OBJECT
private slots:
  void gamepad() {
    using namespace StreamingQt::LauncherInput;
    static_assert(!std::is_copy_constructible_v<PadDevices>);
    QCOMPARE(stickDirection(0, 0, 0), 0u);
    QCOMPARE(stickDirection(19000, 0, 0), bit(Right));
    QCOMPARE(stickDirection(12000, 0, bit(Right)), bit(Right));
    QCOMPARE(stickDirection(9000, 0, bit(Right)), 0u);
    QCOMPARE(stickDirection(-20000, 22000, 0), bit(Down));
    QKeyEvent key(QEvent::KeyPress, Qt::Key_Enter, Qt::NoModifier);
    QCOMPARE(QByteArray(physicalMethod(&key)), QByteArray("keyboard"));
    PadRouter router;
    router.update(nullptr, {{42, "standard", bit(South)}}, true);
    router.update(nullptr, {}, false);
  }

  void packagedScene() {
    QTemporaryDir tmp;
    QVERIFY(tmp.isValid());
    const QDir dir(tmp.path());
    auto write = [&](const QString &name, const QByteArray &data) {
      QFile file(dir.filePath(name));
      return file.open(QIODevice::WriteOnly) && file.write(data) == data.size();
    };
    QVERIFY(StreamingQt::loadLauncherUi(dir).scene.isEmpty());
    const QByteArray binding = R"({"contract":"launcher-ui/1","id":"core.launcher-ui.demo","name":"Example"})";
    QVERIFY(write("launcher-ui.json", binding));
    QVERIFY(StreamingQt::loadLauncherUi(dir).scene.isEmpty());
    QVERIFY(write("Main.qml", "import QtQuick\nItem {}\n"));
    QVERIFY(write("demo.qrc", "<RCC><qresource><file>Main.qml</file></qresource></RCC>"));
    const auto rcc = QStandardPaths::findExecutable("rcc", {
      QLibraryInfo::path(QLibraryInfo::LibraryExecutablesPath),
      QLibraryInfo::path(QLibraryInfo::BinariesPath)});
    QVERIFY2(!rcc.isEmpty(), "Qt's resource compiler is required for the package test");
    const auto archive = dir.filePath("core.launcher-ui.demo.rcc");
    QCOMPARE(QProcess::execute(rcc, {"--binary", dir.filePath("demo.qrc"), "-o", archive}), 0);
    QVERIFY(write("launcher-ui.json", QByteArray(binding).replace("launcher-ui/1", "launcher-ui/2")));
    QVERIFY(StreamingQt::loadLauncherUi(dir).scene.isEmpty());
    QVERIFY(write("launcher-ui.json", binding));
    const auto ui = StreamingQt::loadLauncherUi(dir);
    QCOMPARE(ui.id, QString("core.launcher-ui.demo"));
    QCOMPARE(ui.scene, QUrl("qrc:/Main.qml"));
    QVERIFY(QFile::exists(":/Main.qml"));
    QVERIFY(QResource::unregisterResource(archive));
  }

  void standalone() {
    // No launcher, host, settings, installed plugins or external executable.
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    const auto exe = QCoreApplication::applicationFilePath();
    ClientBridge client(exe, dir.path());
    StreamingQt::Artwork artwork(exe, dir.path());
    QCOMPARE(client.diagnosticsDir(), dir.path());
    QVERIFY(client.calibration() && client.plugins());
    QSignalSpy done(&client, &ClientBridge::done);
    QSignalSpy video(&client, &ClientBridge::videoOutput);
    QSignalSpy snapshot(&client, &ClientBridge::snapshot);
    QSignalSpy connected(&client, &ClientBridge::appConnected);
    const QString ep = "192.0.2.4";
    QVERIFY(!client.run("stream", ep, {"3"}));
    QVERIFY(client.run("restore-library", ep, {}));
    QVERIFY(done.wait());
    QVERIFY(!done.takeFirst().first().toBool());
    QVERIFY(snapshot.isEmpty());

    QVERIFY(client.run("ui-library-v3", ep, {}));
    QVERIFY(done.wait());
    QVERIFY(done.takeFirst().first().toBool());
    QCOMPARE(snapshot.size(), 1);
    QCOMPARE(client.libraryIdentity(), QString("61"));
    QCOMPARE(client.librarySnapshot().games.size(), 1);
    QVERIFY(video.isEmpty());
    QVERIFY(!client.run("stream", "192.0.2.5", {"3"}));
    QVERIFY(client.run("stream", ep, {"3"}));
    QVERIFY(done.wait());
    QVERIFY(done.takeFirst().first().toBool());
    QCOMPARE(connected.size(), 1);
    QCOMPARE(connected.first().first().toString(), QString("3"));
    QVERIFY(!video.isEmpty());
  }
};

int main(int argc, char **argv) {
  QCoreApplication app(argc, argv);
  const auto args = app.arguments().mid(1);
  if (args.value(0) == "ui-library-v3") {
    if (args.mid(1) != QStringList{"192.0.2.4"}) return 1;
    std::puts("host 61 5043 1\nmeta 0 47984 1 0    \n3 0 41");
    return 0;
  }
  if (args.value(0) == "stream") {
    if (args.mid(1) != QStringList{"192.0.2.4", "3", "--library-host=61",
                                   "--launcher-pipe", "--managed-plugins"})
      return 1;
    std::puts("live media connection started");
    return 0;
  }
  AdapterTest test;
  return QTest::qExec(&test, argc, argv);
}

#include "test_adapter.moc"
