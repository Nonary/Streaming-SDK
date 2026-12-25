#pragma once
#include <QDir>
#include <QFileInfo>
#include <QRegularExpression>

namespace StreamingQt {
// Provider handles can be used as local settings keys. Protocols with
// arbitrary addresses can issue a short handle instead.
inline bool providerAddress(const QString &address) {
  static const QRegularExpression token(R"(\A[a-zA-Z0-9\[][a-zA-Z0-9_.:%@\[\]~-]{0,511}\z)");
  return address != "local:demo" && token.match(address).hasMatch();
}

inline bool hasHostProvider(const QString &backend) {
  const auto root = QFileInfo(backend).absoluteDir();
  return root.exists("core-plugins/host-provider.json") && root.exists("core-plugins/session-provider.json");
}

} // namespace StreamingQt
