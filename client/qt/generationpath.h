#pragma once
#include <QDir>
#include <QRegularExpression>

namespace StreamingQt {
// Only an exact, executable-relative portable store can relocate preferences.
// Never accept a plugin, manifest or environment-provided profile path.
inline QString portablePackage(const QString &directory) {
  const auto path = QDir::cleanPath(QDir::fromNativeSeparators(directory));
  static const QRegularExpression store(
      R"(/data/\.generations/(?:[a-f0-9]{16}|[a-f0-9]{64})/image\z)");
  const auto match = store.match(path);
  return match.hasMatch() ? path.left(match.capturedStart()) : path;
}
}
