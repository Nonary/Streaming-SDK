#include <qt/launcherplugins.h>
#include <QCoreApplication>
#include <QDebug>
#include <QDir>
#include <QEventLoop>
#include <QFile>
#include <QTemporaryDir>
#include <cstdio>

using StreamingQt::LauncherPlugins;

// Wait for a terminal reply, ignoring progress notifications.
static bool request(LauncherPlugins &manager, const QString &action,
                    const QVariantList &args = {}, const QString &expected = "ok") {
  QEventLoop loop;
  QObject::connect(&manager, &LauncherPlugins::changed, &loop, [&] {
    if (!manager.busy())
      loop.quit();
  });
  manager.run(action, args);
  if (manager.busy()) {
    QTimer::singleShot(15000, &loop, &QEventLoop::quit);
    loop.exec();
  }
  if (manager.busy() || manager.code() != expected || manager.ok() != (expected == "ok")) {
    qCritical() << action << manager.code() << manager.message();
    return false;
  }
  return true;
}

static QVariantMap row(const QVariantList &rows, const QString &id) {
  for (const auto &entry : rows)
    if (entry.toMap().value("id") == id)
      return entry.toMap();
  return {};
}

int main(int argc, char **argv) {
  QCoreApplication app(argc, argv);
  const auto args = app.arguments().mid(1);
  // The original constructor still sends the exact companion command.
  if (args == QStringList{"plugins", "manage", "state"}) {
    std::puts(R"({"ok":true,"code":"ok","message":"","state":{"installed":[],"available":[],"repositories":[],"providers":[]}})");
    return 0;
  }
  if (args.size() != 1) {
    qCritical("Usage: plugins /absolute/path/to/streaming-plugin-manager");
    return 1;
  }
  LauncherPlugins companion(app.applicationFilePath());
  if (!request(companion, "state") || !companion.loaded())
    return 1;

  QTemporaryDir data(QDir::temp().filePath("viewer data-XXXXXX"));
  QTemporaryDir package(QDir::temp().filePath("viewer package-XXXXXX"));
  auto write = [&](const QString &name, const QByteArray &contents) {
    QFile file(package.filePath(name));
    return file.open(QIODevice::WriteOnly) && file.write(contents) == contents.size();
  };
  if (!data.isValid() || !package.isValid() ||
      !write("client-protocol.json", R"({"id":"core.client-protocol.demo","name":"Demo","contract":"client-protocol/1"})") ||
      !write("core.client-protocol.demo.json", "{}")) {
    qCritical("Cannot create test package");
    return 1;
  }
  LauncherPlugins::Standalone options{"org.example.viewer", "1.0.0", data.path(), package.path()};
  LauncherPlugins manager(args.first(), options);
  const QString repo = "moonlight:collection", filter = "moonlight.shadow-lift";
  if (!request(manager, "state") || !manager.loaded() || !manager.installed().isEmpty() ||
      manager.providers().size() != 1 || row(manager.providers(), "core.client-protocol.demo").isEmpty() ||
      !row(manager.available(), filter).value("installable").toBool()) {
    qCritical("Expected the supplied package and the bundled collection");
    return 1;
  }
  if (!request(manager, "refresh", {repo}) || !request(manager, "install", {repo, filter}))
    return 1;
  const auto revision = row(manager.settingsPages(), filter).value("revision");
  const QVariantMap settings{{"strength", 27}};
  if (!request(manager, "save-settings", {filter, revision, settings}) ||
      !request(manager, "save-settings", {filter, revision, QVariantMap{}}, "stale_settings") ||
      !request(manager, "enable", {filter}))
    return 1;

  LauncherPlugins reopened(args.first(), options);
  if (!request(reopened, "state") ||
      !row(reopened.installed(), filter).value("enabled").toBool() ||
      row(reopened.settingsPages(), filter).value("config").toMap() != settings ||
      !QDir(data.path()).exists(options.appId)) {
    qCritical("The private profile did not retain the selection and settings");
    return 1;
  }
  options.appId = "org.example.other";
  LauncherPlugins other(args.first(), options);
  if (!request(other, "state") || !other.installed().isEmpty()) {
    qCritical("The second app inherited the first app's installation");
    return 1;
  }
  // QProcess must never truncate a profile or package directory.
  options.privateData += QChar::Null;
  LauncherPlugins invalid(args.first(), options);
  if (!request(invalid, "state", {}, "invalid_arguments"))
    return 1;
  std::puts("Qt Core plugin manager verified");
  return 0;
}
