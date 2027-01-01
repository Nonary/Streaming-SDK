#include <qt/client.h>
#include <QtTest>
#include <cstdio>

// Run the actual QProcess launcher against a deterministic, local companion.
// No sockets, live games or installed profiles are used.
using StreamingQt::ClientBridge;
namespace {
class RecordingBridge : public ClientBridge {
public:
  using ClientBridge::ClientBridge;
  bool record = false;
  bool recordPresentation(const QString &endpoint) const override {
    return record && endpoint == "192.0.2.4";
  }
};
QByteArray readLine() {
  char data[128];
  return std::fgets(data, sizeof(data), stdin) ? QByteArray(data).trimmed() : QByteArray();
}
void print(const QByteArray &line) {
  std::puts(line.constData());
  std::fflush(stdout);
}
int companion(const QStringList &args) {
  const auto scenario = qgetenv("VIEWER_CASE");
#if defined(Q_OS_LINUX) || defined(Q_OS_WIN)
  if (scenario == "local-vrr") {
    // Check the initial stream and its resume, with a library refresh between them.
    const auto binding = qgetenv("STREAMING_LAUNCHER_UI");
    if (args.first() == "stream" ? binding != "core.launcher-ui.test.gamepad" : !binding.isNull())
      return 35;
    if (qEnvironmentVariableIsSet("TSUKI_GAMEPAD_UI_STREAM")) return 36;
  }
#endif
  QFile trace(qEnvironmentVariable("VIEWER_TRACE"));
  if (scenario == "local-vrr") {
    const auto expected = "--trace-dir=" + QFileInfo(trace).absolutePath();
    const int count = args.first() == "stream" ? 1 : 0;
    if (args.count(expected) != count || args.filter("--trace-dir").size() != count) return 37;
  }
  if (!trace.open(QFile::ReadWrite | QFile::Append)) return 11;
  if (!trace.seek(0)) return 21;
  const bool after = trace.readAll().contains("stream ");
  trace.write(args.join(' ').toUtf8() + '\n');
  trace.close();
  if (args.first() == "ui-library-v3") {
    const bool stale = after && scenario == "stale";
    const QByteArray stamp(64, stale ? 'b' : 'a');
    const auto id = after && scenario == "another" ? "62" : "61";
    const auto game = after && scenario == "gone" ? "0" : "3";
    print(QByteArray("host ") + id + " 5043 0\nmeta " + game + " 47984 1 0    \nrun " +
          stamp + "\n3 1 41");
    return 0;
  }
  if (args.first() == "ui-quit-session-v1")
    return args.mid(1) == QStringList{"192.0.2.4", "3", "61"} ? 0 : 12;
  if (args.first() != "stream") return 13;
  if (scenario == "recording") return 0;
  if (after) {
    print("live media connection started");
    if (scenario == "local-vsync") {
      return args.contains("--resume") && !args.contains("--launch") &&
             args.filter("--presentation=").size() == 1 &&
             args.contains("--presentation=borderless,0,0") &&
             args.contains("--bitrate=20000") ? 0 : 38;
    }
    if (scenario == "local-automatic") {
      return args.contains("--resume") && args.filter("--bitrate=").size() == 1 &&
             args.contains("--bitrate=57000") ? 0 : 39;
    }
    if (scenario == "local-vrr") {
      return args.contains("--resume") && args.contains("--vrr=1,6ms,9950,90,750,1") &&
             !args.contains("--launch") && !args.contains("--vrr=0") ? 0 : 34;
    }
    return args.contains("--resume") && args.contains("--bitrate=23500") &&
           !args.contains("--launch") && !args.contains("--bitrate=20000") ? 0 : 14;
  }
  print("ui-viewer-ready\nlive media connection started");
  const auto greeting = readLine();
  if (!greeting.startsWith("viewer hello ") || greeting.size() != 45) return 15;
  const auto key = greeting.right(32);
  if (scenario.startsWith("local-")) {
    print("ui-viewer-controls-ready");
    if (readLine() != "viewer controls " + key) return 31;
    const QByteArray rows = R"({"ticket":"5","mouse":false,"fields":[{"handle":3,"key":"quality","owner":"core.video-draw.demo","label":"Quality","kind":"choice","range":["Eco","High"],"selected":0}]})";
    print("ui-viewer-controls invalid " + rows);
    print("ui-viewer-controls " + key + ' ' + rows);
    const bool apply = scenario == "local-vrr" || scenario == "local-vsync" ||
                       scenario == "local-bitrate" || scenario == "local-automatic";
    const bool reconnect = apply || scenario == "local-changed" || scenario == "local-video-changed";
    const QByteArray expected = scenario == "local-guide" ? "guide" :
        scenario == "local-mouse" ? "mouse-on" : scenario == "local-field" ? "field 3 1" :
        reconnect ? "reconnect" : "deny";
    if (readLine() != "viewer 5 " + expected) return 32;
    if (reconnect) {
      print("ui-viewer-commit " + key + " 5");
      if (readLine() != (apply ? "viewer 5 applied" : "viewer 5 deny")) return 33;
    }
    return 0;
  }
  QJsonObject ask{{"op", "end"}};
  if (scenario == "disconnect") ask["op"] = "disconnect";
  if (scenario == "access" || scenario.startsWith("access-")) ask = {{"op","access"},{"scopes",QJsonArray{"visibility.read","metrics.audio"}}};
  if (scenario == "eq-access")
    ask = {{"op","access"},{"scopes",QJsonArray{"audio.levels","audio.equalizer"}}};
  if (scenario == "audio-access")
    ask = {{"op","access"},{"scopes",QJsonArray{"audio.samples","audio.mix"}}};
  if (scenario == "video-access")
    ask = {{"op","access"},{"scopes",QJsonArray{"video.samples","video.monochrome","video.frame.read","video.frame.write","video.frame.transform","video.frame.generate"}}};
  if (scenario == "bad-video-scope")
    ask = {{"op","access"},{"scopes",QJsonArray{"video.capture"}}};
  if (scenario == "bad-audio-scope")
    ask = {{"op","access"},{"scopes",QJsonArray{"audio.device"}}};
  if (scenario == "navigation") ask = {{"op","access"},{"scopes",QJsonArray{"navigation.menu","navigation.buttons","navigation.capture"}}};
  if (scenario == "legacy-menu" || scenario == "protected-menu" || scenario == "bad-focus" ||
      scenario == "all-pads" || scenario == "bad-pads" || scenario == "bad-pads-focus")
    ask = {{"op","access"},{"scopes",QJsonArray{"navigation.menu"}}};
  if (scenario == "controller-activity")
    ask = {{"op","access"},{"scopes",QJsonArray{"controller.activity"}}};
  if (scenario == "players-access")
    ask = {{"op","access"},{"scopes",QJsonArray{"controller.players"}}};
  if (scenario == "player" || scenario == "player-observe" || scenario == "player-deadzone" ||
      scenario == "player-rumble" || scenario.startsWith("bad-player")) {
    ask = {{"op","player"},{"player",2},{"observe",true},{"deadzone",11},{"rumble",40}};
    if (scenario == "player-observe") { ask.remove("deadzone"); ask.remove("rumble"); }
    if (scenario == "player-deadzone") { ask["observe"] = false; ask.remove("rumble"); }
    if (scenario == "player-rumble") { ask["observe"] = false; ask.remove("deadzone"); }
    if (scenario == "bad-player-slot") ask["player"] = 17;
    if (scenario == "bad-player-rumble") ask["rumble"] = 101;
    if (scenario == "bad-player-observe") ask["observe"] = "yes";
  }
  if (scenario == "controller" || scenario.startsWith("bad-controller")) {
    ask = {{"op","controller"},{"deadzone",10},{"rumble",40}};
    if (scenario == "bad-controller-target") ask["slot"] = 2;
    if (scenario == "bad-controller-rumble") ask["rumble"] = 101;
    if (scenario == "bad-controller-radius") ask["deadzone"] = 26;
    if (scenario == "bad-controller-float") ask["rumble"] = 3.5;
    if (scenario == "bad-controller-access")
      ask = {{"op","access"},{"scopes",QJsonArray{"feedback.attenuate"}}};
  }
  if (scenario == "menu-access")
    ask = {{"op","access"},{"scopes",QJsonArray{"ui.menu.contribute","ui.menu.action","ui.menu.read","ui.menu.activate"}}};
  if (scenario == "surface-access")
    ask = {{"op","access"},{"scopes",QJsonArray{"ui.surface.contribute","ui.surface.action","ui.surface.read","ui.surface.activate"}},
           {"fields",QJsonArray{}},{"surface","tools"}};
  if (scenario == "bad-surface-access")
    ask = {{"op","access"},{"scopes",QJsonArray{"ui.menu.read"}},{"fields",QJsonArray{}},{"surface","tools"}};
  if (scenario == "bad-ui-scope")
    ask = {{"op","access"},{"scopes",QJsonArray{"ui.menu.activate"}}};
  if (scenario == "selection" || scenario == "selection-surface" || scenario.startsWith("bad-menu")) {
    ask = {{"op","activate"},{"owner","core.session-hooks.sample"},{"image",QString(64,'b')},{"label","Toggle dot"}};
    if (scenario == "selection-surface") ask["surface"] = "tools";
    if (scenario == "bad-menu-image") ask["image"] = "123";
    if (scenario == "bad-menu-label") ask["label"] = "Clickable\nEnd the game";
    if (scenario == "bad-menu-direction") ask["label"] = QString("Spoof") + QChar(0x202e);
    if (scenario == "bad-menu-command") ask["command"] = "end";
  }
  if (scenario == "fields" || scenario == "transfer")
    ask = {{"op","access"},{"scopes",QJsonArray{"stream.read","fields.read"}},
           {"fields",QJsonArray{QJsonObject{{"contract","video-filter/1"},{"key","brightness"}}}}};
  if (scenario == "video-transfer") ask = {{"op","confirm-video-transfer"}};
  if (scenario == "transfer") ask["combinations"] = QJsonArray{"send-fields"};
  if (scenario == "navigation-send" || scenario == "bad-combination" || scenario == "bad-duplicate")
    ask = {{"op","access"},{"scopes",QJsonArray{"navigation.menu"}},{"fields",QJsonArray{}},
           {"combinations",scenario == "bad-combination" ? QJsonArray{"unknown"} :
              scenario == "bad-duplicate" ? QJsonArray{"send-navigation","send-navigation"} : QJsonArray{"send-navigation"}}};
  if (scenario == "bad-read")
    ask = {{"op","access"},{"scopes",QJsonArray{"fields.read"}},
           {"fields",QJsonArray{QJsonObject{{"contract","video-filter/1"},{"key","bright\nness"}}}}};
  if (scenario == "bad-scope")
    ask = {{"op","access"},{"scopes",QJsonArray{"visibility.change"}}};
  if (scenario == "set" || scenario == "bad-field")
    ask = {{"op","set"},{"owner","core.video-filter.meter"},{"key","brightness"},
           {"value",scenario == "set" ? QJsonValue(175) : QJsonValue("malformed\nlabel")}};
  if (scenario == "reconnect" || scenario == "settings" || scenario == "invalid" || scenario == "write-error")
    ask = {{"op", scenario == "settings" ? "settings" : "reconnect"},
           {"patch", QJsonObject{{"video", QJsonObject{{"kbps", scenario == "invalid" ? -1 : 23500}}}}}};
  if (scenario == "horizon")
    ask = {{"op", "horizon"}, {"horizon_us", 12000},
           {"approved", QJsonObject{{"min", 2000}, {"max", 20000}}}};
  QJsonObject request{{"ticket", "1"}, {"id","core.session-hooks.example"},
                      {"digest", QString(64,'a')}, {"proposal",ask}};
  if (scenario == "access-digest") request["digest"] = QString(64, 'b');
  if (scenario == "access-provider") request["id"] = "core.session-hooks.other";
  if (scenario == "access-scope") {
    ask["scopes"] = QJsonArray{"visibility.read"};
    request["proposal"] = ask;
  }
  if (scenario == "protected-menu" || scenario == "all-pads" || scenario == "bad-pads")
    request["protect_gamepad"] = true;
  if (scenario == "all-pads" || scenario == "bad-pads-focus") request["shared_navigation"] = true;
  if (scenario == "bad-pads") request["shared_navigation"] = 1;
  if (scenario == "bad-focus") request["protect_gamepad"] = "true";
  if (scenario.startsWith("panel-") || scenario.startsWith("bad-panel-")) {
    request["id"] = "core.desktop-input.example";
    request["proposal"] = QJsonObject{{"op","access"},{"scopes",QJsonArray{"navigation.menu"}}};
    request["panel_shortcut"] = scenario == "panel-pair" ? "Start+Select" : "Hold Start";
    if (scenario == "bad-panel-command") request["panel_shortcut"] = "Quit";
    if (scenario == "bad-panel-focus") request["shared_navigation"] = true;
    if (scenario == "panel-other") request["additional_controllers"] = true;
    if (scenario == "bad-panel-other") request["additional_controllers"] = "true";
    if (scenario == "bad-panel-digest") request["digest"] = QJsonValue::Null;
    if (scenario == "bad-panel-scope") request["proposal"] = QJsonObject{{"op","access"},{"scopes",QJsonArray{"navigation.buttons"}}};
    if (scenario == "bad-panel-id") request["id"] = "core.session-hooks.example";
  }
  auto json = QJsonDocument(request).toJson(QJsonDocument::Compact);
  print("ui-viewer-ask invalid " + json); // another process/session
  print("ui-viewer-ask " + key + ' ' + json);
  auto reply = readLine();
  if (scenario == "deny" || scenario.startsWith("access-") || scenario == "invalid" || scenario.startsWith("bad-")) {
    print("ui-viewer-commit " + key + " 1"); // no authorization
    return reply == "viewer 1 deny" ? 0 : 16;
  }
  if (scenario == "panel-other") return reply == "viewer 1 allow-panel-shortcut" ? 0 : 29;
  if (scenario.startsWith("panel-")) return reply == "viewer 1 allow-panel-keys" ? 0 : 28;
  if (scenario == "all-pads") return reply == "viewer 1 allow-controllers" ? 0 : 27;
  if (scenario == "protected-menu") return reply == "viewer 1 allow-focus" ? 0 : 26;
  if (reply != "viewer 1 allow") return 17;
  if (scenario == "legacy-menu") return 0;
  if (scenario == "navigation-send" || scenario == "video-transfer") return 0;
  if (scenario == "transfer") {
    request["ticket"] = "2";
    request["proposal"] = QJsonObject{{"op","confirm-settings-transfer"},{"fields",ask.value("fields")}};
    print("ui-viewer-ask " + key + ' ' + QJsonDocument(request).toJson(QJsonDocument::Compact));
    return readLine() == "viewer 2 allow" ? 0 : 25;
  }
  if (scenario == "selection" || scenario == "selection-surface" || scenario == "controller") {
    // Selection is only an answer. No later stream commit for that ticket.
    print("ui-viewer-commit " + key + " 1");
    request["ticket"] = "2";
    print("ui-viewer-ask " + key + ' ' + QJsonDocument(request).toJson(QJsonDocument::Compact));
    return readLine() == "viewer 2 deny" ? 0 : 22;
  }
  if (scenario == "eq-access" || scenario == "audio-access" || scenario == "video-access") return 0;
  if (scenario == "controller-activity") return 0;
  if (scenario == "players-access" || scenario.startsWith("player")) return 0;
  if (scenario == "access" || scenario == "navigation" || scenario == "set" || scenario == "fields" || scenario == "menu-access" || scenario == "surface-access") return 0;
  print("ui-viewer-commit " + key + " 2"); // wrong outstanding ticket
  if (scenario == "abandoned") return 0;
  print("ui-viewer-commit " + key + " 1");
  const auto applied = readLine();
  if (scenario == "write-error") return applied == "viewer 1 deny" ? 0 : 18;
  if (applied != "viewer 1 applied") return 19;
  if (scenario == "settings" || scenario == "horizon") return 0;
  return readLine().isEmpty() ? 0 : 20;
}
} // namespace

class ViewerTest : public QObject {
  Q_OBJECT
private slots:
  void shaderResourceSelection() {
#if defined(Q_OS_LINUX) || defined(Q_OS_WIN)
    namespace Resources = StreamingQt::DrawResources;
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    QVERIFY(QDir(dir.path()).mkdir("core-plugins"));
    const auto program = dir.filePath("client");
    const QString id = "core.video-draw.test.effect";
    const auto library = dir.filePath("core-plugins/" + id);
    const auto data = dir.filePath(QString::fromUtf8("földer name.dll"));
    const auto resource = QUrl::fromLocalFile(data);
    auto write = [](const QString &path, const QByteArray &header) {
      QFile file(path);
      return file.open(QIODevice::WriteOnly) && file.write(header + QByteArray(64, 'z')) == header.size() + 64;
    };
#ifdef Q_OS_WIN
    const auto draw = id + "=hardware";
    QVERIFY(write(library + ".dll", "MZ"));
#else
    const auto draw = id + "=0000:01:00.0";
    QVERIFY(write(library + ".so", "\177ELF"));
#endif
    QVERIFY(write(data, "MZ"));
    const auto selection = Resources::select(program, id, draw, resource);
    QCOMPARE(Resources::owner(selection), id);
    const auto receipt = QJsonDocument::fromJson(selection.toUtf8()).object();
    QCOMPARE(receipt.value("data").toObject().value("path").toString(), data);
    QCOMPARE(receipt.value("data").toObject().value("digest").toString().size(), 64);
    QCOMPARE(receipt.value("image").toString().size(), 64);
    QVERIFY(Resources::select(program, id, "", resource).isEmpty());
    QVERIFY(Resources::select(program, id + ".alias", draw, resource).isEmpty());
    QVERIFY(Resources::select(program, id, draw, QUrl("https://example.org/preset.dll")).isEmpty());
    QVERIFY(Resources::select(program, id, draw, QUrl("file://server/share/preset.dll")).isEmpty());
    QVERIFY(Resources::select(program, id, draw, resource, resource).isEmpty());
#ifdef Q_OS_LINUX
    const auto helper = dir.filePath("libvkd3d-shader.so.1");
    QVERIFY(write(helper, "\177ELF"));
    const auto pair = Resources::select(program, id, draw, resource, QUrl::fromLocalFile(helper));
    QCOMPARE(Resources::owner(pair), id);
    QVERIFY(QJsonDocument::fromJson(pair.toUtf8()).object().contains("translator"));
#endif
    QVERIFY(write(data, "wrong format"));
    QVERIFY(Resources::select(program, id, draw, resource).isEmpty());
    QSettings::setDefaultFormat(QSettings::IniFormat);
    QSettings::setPath(QSettings::IniFormat, QSettings::UserScope, dir.path());
    QCoreApplication::setOrganizationName("ViewerResourcesTest");
    StreamingQt::PermissionSettings permissions;
    permissions.setValue(Resources::key, selection);
    auto env = pluginWorkerEnvironment(true, "");
    QVERIFY(!env.contains("STREAMING_DRAW_RESOURCES"));
    configureDrawResources(env, permissions);
    QVERIFY(!env.contains("STREAMING_DRAW_RESOURCES"));
    permissions.setValue("launcher/v1/drawGpu", draw);
    configureDrawResources(env, permissions);
    QCOMPARE(env.value("STREAMING_DRAW_RESOURCES"), selection);
#endif
  }

  void launcherPresentation() {
#if defined(Q_OS_LINUX) || defined(Q_OS_WIN)
    const auto key = QStringLiteral("STREAMING_LAUNCHER_UI");
    const auto id = QStringLiteral("core.launcher-ui.test.gamepad");
    QVERIFY(!pluginWorkerEnvironment(false, id).contains(key));
    QVERIFY(!pluginWorkerEnvironment(true, "").contains(key));
    QVERIFY(!pluginWorkerEnvironment(true, id + "\n").contains(key));
    QVERIFY(!pluginWorkerEnvironment(true, id + "/other").contains(key));
    QVERIFY(!pluginWorkerEnvironment(true, id + QString(64, 'x')).contains(key));
    if (coreSandboxActive()) {
      const auto env = pluginWorkerEnvironment(true, id);
      QCOMPARE(env.value(key), id);
      QVERIFY(!env.contains("TSUKI_GAMEPAD_UI_STREAM"));
    }
    QVERIFY(StreamingQt::ClientBridge::staticMetaObject.indexOfMethod("setLauncherBinding(QString)") < 0);
#endif
  }

  void localDevices() {
    using StreamingQt::ViewerControl;
    const auto main = ViewerControl::read({{"fields", QJsonArray{}}, {"mouse", QJsonValue::Null},
                                            {"controllers", true}}, {});
    QCOMPARE(main.size(), 1);
    QCOMPARE(main.first().command(0), "controllers");
    QVERIFY(main.first().question(0).isEmpty());
    QJsonObject row{{"slot", 2}, {"name", "My Pad (USB)"}, {"power", QJsonArray{2, 71}},
                    {"saved", false}, {"shared", false}, {"identify", true}};
    QJsonObject body{{"source", QJsonArray{"core.controller-source.demo", "0123456789abcdef"}}};
    const auto read = [&]() {
      body["devices"] = QJsonArray{row};
      return ViewerControl::read(body, "1,6ms,9950,90,750,1");
    };
    QCOMPARE(read().size(), 1);
    auto item = read().first();
    QCOMPARE(item.kind, ViewerControl::Device);
    QVERIFY(item.label.contains("P2") && item.owner.contains("71%"));
    QCOMPARE(item.command(0), "deny");
    QCOMPARE(item.command(1), "device 2 identify");
    QCOMPARE(item.command(2), "device 2 share");
    QVERIFY(item.question(2).contains("0123456789abcdef") && item.question(2).contains("P2"));
    row["shared"] = true;
    QCOMPARE(read().first().command(2), "device 2 stop");
    row["saved"] = true;
    QCOMPARE(read().first().command(2), "deny");
    row["identify"] = false;
    QCOMPARE(read().first().command(1), "deny");
    row["shared"] = false;
    QVERIFY(read().isEmpty());
    row["saved"] = false;
    QCOMPARE(read().first().command(1), "device 2 share");
    body["source"] = QJsonArray{"core.controller-source.demo", "bad"};
    QVERIFY(read().isEmpty());
    body["source"] = QJsonValue::Null;
    QCOMPARE(read().first().command(1), "deny");
    body["devices"] = QJsonArray{row, row};
    QVERIFY(ViewerControl::read(body, {}).isEmpty());
    body["fields"] = QJsonArray{};
    QVERIFY(read().isEmpty());
    body.remove("fields");
    row["power"] = QJsonArray{1, 150};
    QVERIFY(read().isEmpty());
    row["power"] = QJsonArray{3, 255};
    QVERIFY(read().first().owner.contains("Wired"));
    row["name"] = "My Pad\nApprove";
    QVERIFY(read().isEmpty());
    row["name"] = "Pad";
    row["slot"] = 17;
    QVERIFY(read().isEmpty());
  }

  void localChoices() {
    using StreamingQt::ViewerControl;
    QJsonObject field{{"owner", "core.video-draw.demo"}, {"label","Quality"}, {"key", "quality"},
                      {"handle", 1}, {"kind", "integer"}, {"range", QJsonArray{-20, 100}}, {"selected", 10}};
    const auto rows = [&] {
      return ViewerControl::read({{"mouse", QJsonValue::Null}, {"fields", QJsonArray{field, field}}}, {});
    };
    QCOMPARE(rows().size(), 1);
    const auto row = rows().front();
    QCOMPARE(row.value(0), "-20");
    QCOMPARE(row.value(120), "100");
    QCOMPARE(row.command(120), "field 1 120");
    for (int i : {-1, 10, 121}) QCOMPARE(row.command(i), "deny");
    field["range"] = QJsonArray{-2147483647, 2147483647};
    QVERIFY(rows().isEmpty());
    field["kind"] = "choice";
    field["selected"] = 0;
    field["range"] = QJsonArray{"On", "Off\nIgnore"};
    QVERIFY(rows().isEmpty());
    field["kind"] = "boolean";
    field["range"] = QJsonValue::Null;
    QCOMPARE(rows().size(), 1);
    field["owner"] = "core.demo\nGuide";
    QVERIFY(rows().isEmpty());
  }

  void trustedRecording() {
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    const auto location = dir.filePath("private recording");
    qputenv("VIEWER_TRACE", dir.filePath("log").toUtf8());
    qputenv("VIEWER_CASE", "recording");
    RecordingBridge bridge(QCoreApplication::applicationFilePath(), location);
    QVERIFY(bridge.metaObject()->indexOfMethod("recordPresentation(QString)") < 0);
    QSignalSpy done(&bridge, &ClientBridge::done);
    const auto ep = QStringLiteral("192.0.2.4");
    QVERIFY(bridge.run("ui-library-v3", ep, {}));
    QVERIFY(done.wait());
    QVERIFY(done.takeFirst().first().toBool());
    const auto binding = QStringLiteral("core.launcher-ui.sample");
    const QStringList args{"3", "--resume"};
    bridge.setLauncherBinding(binding);
    QVERIFY(!bridge.run("stream", ep, args + QStringList{"--trace-dir=/untrusted"}));
    QVERIFY(!bridge.run("stream", ep, args + QStringList{"--trace-dir", "/untrusted"}));
    for (int pass = 0; pass != 4; ++pass) {
      bridge.record = pass != 0;
      if (pass == 2) bridge.setLauncherBinding(binding + "/other");
      if (pass == 3) bridge.setLauncherBinding({});
      QVERIFY(bridge.run("stream", ep, args));
      QVERIFY(done.wait());
      QVERIFY(done.takeFirst().first().toBool());
      QFile log(dir.filePath("log"));
      QVERIFY(log.open(QIODevice::ReadOnly));
      const auto lines = log.readAll().trimmed().split('\n');
      QCOMPARE(lines.size(), pass + 2);
      QVERIFY(!lines.first().contains("--trace-dir"));
      QCOMPARE(lines.last().count("--trace-dir"), pass == 1 ? 1 : 0);
      QCOMPARE(lines.last().contains(("--trace-dir=" + location).toUtf8()), pass == 1);
    }
  }

  void localControls_data() {
    QTest::addColumn<QByteArray>("scenario");
    for (const auto name : {"local-guide", "local-mouse", "local-field", "local-vrr",
                            "local-deny", "local-cancel", "local-stale", "local-changed",
                            "local-mismatch", "local-invalid"})
      QTest::newRow(name) << QByteArray(name);
  }
  void localControls() {
    QFETCH(QByteArray, scenario);
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    qputenv("VIEWER_TRACE", dir.filePath("log").toUtf8());
    qputenv("VIEWER_CASE", scenario);
    RecordingBridge bridge(QCoreApplication::applicationFilePath(), dir.path());
    bridge.record = true;
    if (scenario == "local-vrr") bridge.setLauncherBinding("core.launcher-ui.test.gamepad");
    StreamingQt::ViewerHost host;
    int selections = 0, prompts = 0, writes = 0;
    QString profile = "0,6ms,9950,90,750,1";
    if (scenario == "local-mismatch") profile[0] = '1';
    host.choose = [&](const QList<StreamingQt::ViewerControl> &rows, StreamingQt::ViewerHost::Selection pick) {
      ++selections;
      if (scenario == "local-mismatch") {
        QCOMPARE(rows.size(), 3);
        QCOMPARE(rows[2].kind, StreamingQt::ViewerControl::Field);
        pick(-1, -1);
        return;
      }
      QCOMPARE(rows.size(), 4);
      QCOMPARE(rows[3].label, "Quality");
      QCOMPARE(rows[2].selected, 0);
      if (scenario == "local-cancel") pick(-1, -1);
      else if (scenario == "local-invalid") pick(3, 9);
      else if (scenario == "local-guide") pick(0, 0);
      else if (scenario == "local-mouse") pick(1, 1);
      else if (scenario == "local-vrr" || scenario == "local-stale" || scenario == "local-changed") pick(2, 1);
      else pick(3, 1);
      pick(0, 0); // Cannot replay a selection.
    };
    host.ask = [&](const QString &text, StreamingQt::ViewerHost::Decision answer) {
      ++prompts;
      if (scenario == "local-field")
        QVERIFY(text.contains("core.video-draw.demo") && text.contains("Eco") && text.contains("High"));
      if (scenario == "local-stale") profile = "0,10ms,9950,90,750,1";
      answer(scenario != "local-deny");
      if (scenario == "local-changed") profile = "0,9ms,9950,90,750,1";
      answer(true); // A late approval cannot reverse a refusal.
    };
    host.timing = [&](const QString &, const QString &) { return profile; };
    host.save = [&](const QString &ep, const QString &app, const QJsonObject &patch) {
      ++writes;
      return ep == "192.0.2.4" && app == "3" &&
             patch == QJsonObject{{"vrr", "1,6ms,9950,90,750,1"}};
    };
    bridge.installViewerHost(host);
    QSignalSpy done(&bridge, &ClientBridge::done);
    QVERIFY(bridge.run("ui-library-v3", "192.0.2.4", {}));
    QVERIFY(done.wait());
    QVERIFY(done.takeFirst().first().toBool());
    QVERIFY(bridge.run("stream", "192.0.2.4", {"3", "--resume", "--bitrate=20000", "--vrr=0"}));
    QVERIFY(done.wait());
    QVERIFY(done.takeFirst().first().toBool());
    QCOMPARE(selections, 1);
    QCOMPARE(prompts, scenario == "local-cancel" || scenario == "local-invalid" ||
                      scenario == "local-mismatch" ? 0 : 1);
    QCOMPARE(writes, scenario == "local-vrr" ? 1 : 0);
  }

  void localVideoRows() {
    using StreamingQt::ViewerControl;
    const QJsonObject menu{{"mouse", QJsonValue::Null}, {"fields", QJsonArray{}}};
    QJsonObject video{{"vsync", true}, {"kbps", 0}, {"codec", "hevc"}};
    QStringList flags{"--presentation=borderless,1,1", "--bitrate=57000", "--profile=hevc"};
    const auto rows = [&] { return ViewerControl::read(menu, {}, video, flags); };
    QCOMPARE(rows().size(), 2);
    const auto standard = rows().last();
    QCOMPARE(standard.kind, ViewerControl::Bitrate);
    QCOMPARE(standard.selected, 0);
    QCOMPARE(standard.value(0), "Automatic");
    QCOMPARE(standard.value(47), "23.5 Mbps");
    QCOMPARE(standard.value(standard.last), "150 Mbps");
    QVERIFY(standard.question(0).isEmpty());
    QVERIFY(standard.question(standard.last + 1).isEmpty());
    QCOMPARE(standard.command(1), "deny"); // No worker command for profile changes.
    video["unlocked"] = true;
    QCOMPARE(rows().last().value(1000), "500 Mbps");
    video["kbps"] = 20000; // Saved value no longer matches the launch.
    QCOMPARE(rows().size(), 1);
    video["vsync"] = false;
    QVERIFY(rows().isEmpty());
    video = {{"codec", "pyrowave10"}, {"kbps", 0}};
    QVERIFY(rows().isEmpty());
    flags = {"--profile=pyrowave10-hdr", "--bitrate=280000"};
    QCOMPARE(rows().size(), 1);
    QCOMPARE(rows().first().value(1), "5 Mbps");
    QCOMPARE(rows().first().value(600), "3000 Mbps");
    flags.append("--bitrate=280000");
    QVERIFY(rows().isEmpty());
    flags = {"--profile=pyrowave", "--bitrate=500"};
    QVERIFY(rows().isEmpty());
  }

  void localVideo_data() {
    QTest::addColumn<QByteArray>("scenario");
    for (const auto name : {"local-vsync", "local-bitrate", "local-automatic", "local-video-stale",
                            "local-video-deny", "local-video-changed"})
      QTest::newRow(name) << QByteArray(name);
  }
  void localVideo() {
    QFETCH(QByteArray, scenario);
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    qputenv("VIEWER_TRACE", dir.filePath("log").toUtf8());
    qputenv("VIEWER_CASE", scenario);
    RecordingBridge bridge(QCoreApplication::applicationFilePath(), dir.path());
    StreamingQt::ViewerHost host;
    QJsonObject video{{"vsync", true}, {"kbps", 20000}};
    const bool sync = scenario == "local-vsync";
    const bool automatic = scenario == "local-automatic";
    int prompts = 0, saves = 0, recommendations = 0;
    host.automaticRate = [&](const QString &ep, const QString &app, const QStringList &flags) {
      ++recommendations;
      return ep == "192.0.2.4" && app == "3" && flags.contains("--mode=2560x1440x120") &&
             flags.filter("--bitrate=").isEmpty() ? 57000 : 0;
    };
    host.video = [&](const QString &ep, const QString &app) {
      return ep == "192.0.2.4" && app == "3" ? video : QJsonObject{};
    };
    host.choose = [&](const QList<StreamingQt::ViewerControl> &rows, StreamingQt::ViewerHost::Selection pick) {
      QCOMPARE(rows.size(), 5);
      QCOMPARE(rows[3].kind, StreamingQt::ViewerControl::Vsync);
      QCOMPARE(rows[4].kind, StreamingQt::ViewerControl::Bitrate);
      QCOMPARE(rows[4].selected, 40);
      pick(sync ? 3 : 4, sync || automatic ? 0 : 47);
      pick(0, 0);
    };
    host.ask = [&](const QString &text, StreamingQt::ViewerHost::Decision reply) {
      ++prompts;
      QVERIFY(text.contains(sync ? "V-Sync" : automatic ? "20 Mbps to Automatic" : "20 Mbps to 23.5 Mbps"));
      if (scenario == "local-video-stale") video["kbps"] = 21000;
      reply(scenario != "local-video-deny");
      if (scenario == "local-video-changed") video = {};
      reply(true);
    };
    host.save = [&](const QString &ep, const QString &app, const QJsonObject &patch) {
      ++saves;
      const auto field = sync ? QJsonObject{{"vsync", false}} : QJsonObject{{"kbps", automatic ? 0 : 23500}};
      return ep == "192.0.2.4" && app == "3" && patch == QJsonObject{{"video", field}};
    };
    bridge.installViewerHost(host);
    QSignalSpy done(&bridge, &ClientBridge::done);
    QVERIFY(bridge.run("ui-library-v3", "192.0.2.4", {}));
    QVERIFY(done.wait());
    QVERIFY(done.takeFirst().first().toBool());
    QVERIFY(bridge.run("stream", "192.0.2.4", {"3", "--resume", "--bitrate=20000",
                                              "--presentation=borderless,1,1", "--mode=2560x1440x120"}));
    QVERIFY(done.wait());
    QVERIFY(done.takeFirst().first().toBool());
    QCOMPARE(prompts, 1);
    QCOMPARE(saves, sync || automatic || scenario == "local-bitrate" ? 1 : 0);
    QCOMPARE(recommendations, automatic ? 1 : 0);
  }

  void rememberOnlyAccess() {
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    QSettings::setDefaultFormat(QSettings::IniFormat);
    QSettings::setPath(QSettings::IniFormat, QSettings::UserScope, dir.path());
    QCoreApplication::setOrganizationName("ViewerPermissionTest");
    int prompts = 0;
    for (auto scenario : {"access", "access", "fields", "transfer", "transfer", "disconnect", "disconnect",
                          "legacy-menu", "protected-menu", "protected-menu", "legacy-menu", "bad-focus", "bad-pads",
                          "bad-pads-focus", "all-pads", "all-pads", "protected-menu", "bad-panel-id",
                          "bad-panel-command", "bad-panel-scope", "bad-panel-focus", "bad-panel-digest",
                          "panel-hold", "panel-hold", "panel-pair", "bad-panel-other", "panel-other",
                          "panel-other", "panel-hold"}) {
      qputenv("VIEWER_TRACE", dir.filePath(QString::number(prompts) + "-" + scenario).toUtf8());
      qputenv("VIEWER_CASE", scenario);
      ClientBridge bridge(QCoreApplication::applicationFilePath(), dir.path());
      bridge.installViewerHost({[&](const QString &text, StreamingQt::ViewerHost::Decision answer) {
        if (QByteArray(scenario).startsWith("panel-")) {
          QVERIFY(text.contains("core.desktop-input.example") && text.contains("1.5 seconds to disconnect"));
          QVERIFY(text.contains(QByteArray(scenario) == "panel-pair" ? "Start+Select or" : "Hold Start"));
          QCOMPARE(text.contains("controllers 2–16"), QByteArray(scenario) == "panel-other");
        }
        if (QByteArray(scenario) == "all-pads") {
          QCOMPARE(prompts, 10);
          QVERIFY(text.contains("from all controllers") && text.contains("D-pad, stick"));
          QVERIFY(!text.contains("player one's"));
        }
        if (QByteArray(scenario) == "protected-menu") {
          QCOMPARE(prompts, 9);
          QVERIFY(text.contains("pauses player one") && text.contains("Start+Y goes back"));
        }
        if (QByteArray(scenario) == "legacy-menu") QVERIFY(!text.contains("pauses player one"));
        if (QByteArray(scenario) == "transfer") {
          QVERIFY(text.contains("192.0.2.4") && text.contains("brightness"));
          QVERIFY(!text.contains("Remember this approval"));
          QVERIFY(text.contains(prompts % 2 == 0 ? "Separate confirmation" : "Allow this combination"));
        }
        ++prompts;
        answer(true);
      }, {}, {}, true});
      QSignalSpy done(&bridge, &ClientBridge::done);
      QVERIFY(bridge.run("ui-library-v3", "192.0.2.4", {}));
      QVERIFY(done.wait());
      QVERIFY(done.takeFirst().first().toBool());
      QVERIFY(bridge.run("stream", "192.0.2.4", {"3", "--resume","--bitrate=20000"}));
      QVERIFY(done.wait());
      QVERIFY(done.takeFirst().first().toBool());
    }
    QCOMPARE(prompts, 14);
  }

  void savedAccessRequiresExplicitConsent() {
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    QSettings::setDefaultFormat(QSettings::IniFormat);
    for (auto scope : {QSettings::UserScope, QSettings::SystemScope})
      QSettings::setPath(QSettings::IniFormat, scope, dir.path());
    QCoreApplication::setOrganizationName("ViewerConsentTest");
    QSettings profile;
    profile.setFallbacksEnabled(false);
    QVERIFY(QDir::fromNativeSeparators(profile.fileName()).startsWith(dir.path() + '/'));
    int launches = 0;
    auto request = [&](bool approve, int expectedPrompts,
                       const char *scenario = "access-denied", const QString &endpoint = "192.0.2.4") {
      qputenv("VIEWER_TRACE", dir.filePath(QString::number(++launches)).toUtf8());
      qputenv("VIEWER_CASE", approve ? "access" : scenario);
      int prompts = 0;
      ClientBridge bridge(QCoreApplication::applicationFilePath(), dir.path());
      bridge.installViewerHost({[&](const QString &text, StreamingQt::ViewerHost::Decision answer) {
        QVERIFY(text.contains("Remember this approval"));
        ++prompts;
        answer(approve);
      }, {}, {}, true});
      QSignalSpy done(&bridge, &ClientBridge::done);
      QVERIFY(bridge.run("ui-library-v3", endpoint, {}));
      QVERIFY(done.wait());
      QVERIFY(done.takeFirst().first().toBool());
      QVERIFY(bridge.run("stream", endpoint, {"3", "--resume", "--bitrate=20000"}));
      QVERIFY(done.wait());
      QCOMPARE(prompts, expectedPrompts);
      QVERIFY(done.takeFirst().first().toBool());
    };
    request(false, 1);
    QVERIFY(profile.allKeys().isEmpty());
    request(true, 1);
    QCOMPARE(profile.allKeys().size(), 1);
    const auto key = profile.allKeys().first();
    QVERIFY(key.startsWith("viewerPermissions/v1/"));
    request(true, 0);
    for (const auto *changed : {"access-digest", "access-provider", "access-scope"})
      request(false, 1, changed);
    request(false, 1, "access-denied", "192.0.2.5");
    profile.setValue(key, QStringLiteral("true")); // INI round-trip
    request(true, 0);
    for (const auto &invalid : QVariantList{false, 1, "1", "yes", "TRUE", "true ",
                                            QByteArray("true"), QStringList{"true"}}) {
      profile.setValue(key, invalid);
      request(false, 1);
      QCOMPARE(profile.value(key), invalid);
    }
    profile.remove(key);
    QSettings inherited(QSettings::IniFormat, QSettings::UserScope, profile.organizationName());
    inherited.setValue(key, true);
    QVERIFY(QSettings().value(key).toBool());
    request(false, 1);
    QVERIFY(!profile.contains(key));
  }

  void rememberSetOnlyOnce() {
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    QSettings::setDefaultFormat(QSettings::IniFormat);
    QSettings::setPath(QSettings::IniFormat, QSettings::UserScope, dir.path());
    QCoreApplication::setOrganizationName("ViewerSetPermissionTest");
    for (int run = 0; run < 2; ++run) {
      int prompts = 0;
      qputenv("VIEWER_TRACE", dir.filePath(QString("set-%1").arg(run)).toUtf8());
      qputenv("VIEWER_CASE", "set");
      ClientBridge bridge(QCoreApplication::applicationFilePath(), dir.path());
      bridge.installViewerHost({[&](const QString &text, StreamingQt::ViewerHost::Decision answer) {
        ++prompts;
        QVERIFY(text.contains("brightness = 175"));
        QVERIFY(text.contains("Remember this approval"));
        answer(true);
      }, {}, {}, true});
      QSignalSpy done(&bridge, &ClientBridge::done);
      QVERIFY(bridge.run("ui-library-v3", "192.0.2.4", {}));
      QVERIFY(done.wait());
      QVERIFY(done.takeFirst().first().toBool());
      QVERIFY(bridge.run("stream", "192.0.2.4", {"3", "--resume", "--bitrate=20000"}));
      QVERIFY(done.wait());
      QVERIFY(done.takeFirst().first().toBool());
      QCOMPARE(prompts, run == 0 ? 1 : 0);
    }
  }

  void effects_data() {
    QTest::addColumn<QByteArray>("scenario");
    for (const auto *s : {"access", "navigation", "video-transfer", "navigation-send", "bad-combination", "bad-duplicate", "fields", "set", "bad-field", "settings", "reconnect", "disconnect", "end", "deny",
                          "eq-access", "audio-access", "bad-audio-scope", "video-access", "bad-video-scope",
                          "controller-activity", "players-access", "player", "player-observe", "player-deadzone", "player-rumble",
                          "bad-player-slot", "bad-player-rumble", "bad-player-observe",
                          "controller", "bad-controller-target", "bad-controller-rumble",
                          "bad-controller-radius", "bad-controller-float", "bad-controller-access",
                          "menu-access", "surface-access", "bad-surface-access", "selection", "selection-surface", "bad-ui-scope", "bad-menu-image", "bad-menu-label", "bad-menu-direction", "bad-menu-command",
                          "bad-read", "bad-scope", "invalid", "write-error", "horizon", "abandoned", "another", "gone", "stale"})
      QTest::newRow(s) << QByteArray(s);
  }

  void effects() {
    QFETCH(QByteArray,scenario);
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    qputenv("VIEWER_TRACE", dir.filePath("trace").toUtf8());
    qputenv("VIEWER_CASE", scenario);
    const QString endpoint = "192.0.2.4";
    int prompts = 0, writes = 0;
    ClientBridge bridge(QCoreApplication::applicationFilePath(), dir.path());
    bridge.installViewerHost({
      [&](const QString &text, StreamingQt::ViewerHost::Decision done) {
        ++prompts;
        QVERIFY(text.contains("core.session-hooks.example"));
        if (scenario == "video-transfer") QVERIFY(text.contains("compressed video") && text.contains("192.0.2.4"));
        if (scenario == "navigation-send") QVERIFY(text.contains("menu button presses to 192.0.2.4"));
        if (scenario == "end") QVERIFY(text.contains("end the game"));
        if (scenario == "disconnect") QVERIFY(text.contains("keep running"));
        if (scenario == "settings" || scenario == "reconnect") QVERIFY(text.contains("23500"));
        if (scenario == "horizon") QVERIFY(text.contains("12000") && text.contains("2000") && text.contains("20000") && text.contains("queue horizon"));
        if (scenario == "fields") QVERIFY(text.contains("bitrate") && text.contains("video-filter/1 / brightness"));
        if (scenario == "navigation") {
          QVERIFY(text.contains("Start+Y") && text.contains("menu has focus"));
          QVERIFY(text.contains("including during gameplay") && text.contains("pause player one's controller"));
        }
        if (scenario == "controller-activity") QVERIFY(text.contains("stick movement") && text.contains("5%"));
        if (scenario == "players-access") QVERIFY(text.contains("additional players") && text.contains("player-specific"));
        if (scenario == "player") {
          QVERIFY(text.contains("player 2") && text.contains("11%") && text.contains("40%"));
          QVERIFY(text.contains("only to player 2"));
        }
        if (scenario == "player-observe") QVERIFY(text.contains("Read player 2's stick movement"));
        if (scenario == "player-deadzone") QVERIFY(text.contains("11%") && !text.contains("rumble"));
        if (scenario == "player-rumble") QVERIFY(text.contains("40%") && !text.contains("Read player 2's"));
        if (scenario == "controller") {
          QVERIFY(text.contains("10%") && text.contains("40%"));
          QVERIFY(text.contains("player one") && text.contains("rumble"));
        }
        if (scenario == "access") QVERIFY(!text.contains("voices") && !text.contains("mute game audio"));
        if (scenario == "video-access") QVERIFY(text.contains("64 x 36") && text.contains("private content") && text.contains("monochrome") && text.contains("replace") && text.contains("frame"));
        if (scenario == "eq-access") {
          QVERIFY(text.contains("bass") && text.contains("peak and RMS") && text.contains("mute game audio"));
          QVERIFY(!text.contains("voices"));
        }
        if (scenario == "audio-access") QVERIFY(text.contains("voices") && text.contains("mute game audio"));
        if (scenario == "menu-access") {
          QVERIFY(text.contains("share a text row") && text.contains("receive confirmed selections"));
          QVERIFY(text.contains("read menu labels") && text.contains("request confirmation"));
        }
        if (scenario == "surface-access") QVERIFY(text.contains("named “tools” surface"));
        if (scenario == "selection") {
          QVERIFY(text.contains("core.session-hooks.sample") && text.contains("Toggle dot"));
          QVERIFY(text.contains(QString(16, 'a')) && text.contains(QString(16, 'b')));
        }
        if (scenario == "selection-surface") QVERIFY(text.contains("surface “tools”") && text.contains("Toggle dot"));
        if (scenario == "set") QVERIFY(text.contains("core.video-filter.meter") && text.contains("brightness = 175"));
        done(scenario != "deny" && prompts == 1);
      }, {},
      [&](const QString &ep, const QString &app, const QJsonObject &patch) {
        ++writes;
        return ep == endpoint && app == "3" && patch["video"].toObject()["kbps"] == 23500
            && scenario != "write-error";
      }});
    QSignalSpy done(&bridge, &ClientBridge::done), logs(&bridge, &ClientBridge::videoOutput);
    QVERIFY(bridge.run("ui-library-v3", endpoint, {}));
    QVERIFY(done.wait());
    QVERIFY(done.takeFirst().first().toBool());
    QVERIFY(bridge.run("stream", endpoint, {"3", "--resume","--bitrate=20000"}));
    QVERIFY(done.wait());
    QCOMPARE(done.takeFirst().first().toBool(),
             scenario != "another" && scenario != "gone" && scenario != "stale");
    QCOMPARE(prompts, scenario == "invalid" || scenario.startsWith("bad-") ? 0 :
             scenario == "selection" || scenario == "selection-surface" || scenario == "controller" ? 2 : 1);
    QCOMPARE(writes, scenario == "settings" || scenario == "reconnect" || scenario == "write-error" ? 1 : 0);
    QFile trace(dir.filePath("trace"));
    QVERIFY(trace.open(QFile::ReadOnly));
    auto commands = trace.readAll();
    QCOMPARE(commands.count("ui-quit-session-v1 "), scenario == "end" ? 1 : 0);
    QCOMPARE(commands.count("stream "), scenario == "reconnect" ? 2 : 1);
    QCOMPARE(commands.count("ui-library-v3 "),
             scenario == "reconnect" || scenario == "end" || scenario == "another" ||
             scenario == "gone" || scenario == "stale" ? 2 : 1);
    for (const auto &log : logs) QVERIFY(!log.at(1).toByteArray().contains("ui-viewer-"));
  }
};

int main(int argc,char **argv) {
  QCoreApplication app(argc,argv);
  const auto args = app.arguments().mid(1);
  if (!args.isEmpty() && !qgetenv("VIEWER_TRACE").isEmpty()) return companion(args);
  ViewerTest test;
  return QTest::qExec(&test,argc,argv);
}

#include "test_viewer.moc"
