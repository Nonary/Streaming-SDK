#pragma once
#include <QProcess>
#include <QJsonArray>
#include <QDebug>
#include <QDir>
#include <QFile>
#include <QFileInfo>
#include <QJsonDocument>
#include <QJsonObject>
#include <QRegularExpression>
#include <QResource>
#include <QUrl>

namespace StreamingQt {
// launcher-ui/1 is a trusted *application package* slot. A repository, a
// preference or a CLI URL must never be able to select executable QML.
struct LauncherUi {
  QUrl scene;
  QString id;
};

// Accept a trusted package directory and an optional companion executable.
// Without an absolute companion path only the bundled scene is eligible.
inline LauncherUi loadLauncherUi(const QDir &directory, const QString &backend = {}) {
  if (!directory.isAbsolute()) return {};
  QFile binding(directory.filePath("launcher-ui.json"));
  if (!binding.open(QIODevice::ReadOnly)) return {};
  const auto bytes = binding.read(4097);
  if (bytes.size() > 4096) return {};
  const auto descriptor = QJsonDocument::fromJson(bytes).object();
  const auto id = descriptor.value("id").toString();
  const auto name = descriptor.value("name").toString();
  static const QRegularExpression allowed(QStringLiteral(R"(\Acore\.launcher-ui(?:\.[a-z][a-z0-9-]*)*\z)"));
  if (descriptor.value("contract").toString() != "launcher-ui/1" ||
      id.size() > 64 || !allowed.match(id).hasMatch() ||
      name.trimmed().isEmpty() || name.toUtf8().size() > 128) return {};
  for (auto ch : name) if (ch.category() == QChar::Other_Control) return {};
  const auto bundled = directory.filePath(id + ".rcc");
  auto load = [](const QString &path) {
    if (!QResource::registerResource(path)) return false;
    if (QFile::exists(":/Main.qml")) return true;
    QResource::unregisterResource(path);
    return false;
  };
  bool updated = false;
  if (QDir::isAbsolutePath(backend) && qEnvironmentVariableIsSet("STREAMING_MODULES") &&
      QFileInfo(bundled).isFile()) {
    // The backend verifies the pinned signature, identity and digest. QML
    // never supplies the path or signing authority.
    QProcess verifier;
    verifier.start(backend, {"modules", "launcher-path", id});
    if (verifier.waitForFinished(5000) && verifier.exitStatus() == QProcess::NormalExit &&
        verifier.exitCode() == 0) {
      const auto reply = verifier.readAllStandardOutput().trimmed();
      const auto files = QJsonDocument::fromJson("[" + reply + "]").array();
      if (files.size() == 1 && QDir::isAbsolutePath(files.first().toString()))
        updated = load(files.first().toString());
    }
  }
  if (!updated && !load(bundled)) return {};
  qInfo().noquote() << "[launcher] loaded" << id << "(launcher-ui/1)";
  return {QUrl(QStringLiteral("qrc:/Main.qml")), id};
}
} // namespace StreamingQt
