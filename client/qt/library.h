#pragma once
#include <QByteArray>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QRegularExpression>
#include <QSet>
#include <QVariantList>
#include <utility>

namespace StreamingQt {
// ui-library-v3: validate the whole authenticated snapshot before publishing
// it.
struct LibrarySnapshot {
  QString identity, name;
  QVariantList games;
  bool idle = false;
  QVariantMap info, providerFields;
  QStringList overflow;
  QString runStamp;
  // Only the packaged protocol can request extra text. Keep it separate from
  // the host's launch identifiers, display values and local library state.
  // Up to 16 protocol plugins can each request 16 fields and 4 KiB of text.
  static constexpr qsizetype MaxFields = 16 * 16, MaxText = 16 * 4096;
  static bool metadata(const QByteArray &hex, QVariantMap &game, QStringList *overflow = nullptr) {
    if (hex.size() > (overflow ? 524288 : 2 * MaxText)) return false;
    const auto bytes = QByteArray::fromHex(hex);
    if (bytes.toHex() != hex) return false;
    const auto doc = QJsonDocument::fromJson(bytes);
    if (!doc.isObject()) return false;
    auto data = doc.object();
    const auto validText = [](const QJsonValue &value) {
      static const QRegularExpression controls(
          QStringLiteral(R"([\p{Cc}\x{061c}\x{200e}\x{200f}\x{2028}-\x{202e}\x{2066}-\x{2069}])"));
      const auto s = value.toString();
      return !s.trimmed().isEmpty() && s.isValidUtf16() &&
             s.toUtf8().size() <= 256 && !controls.match(s).hasMatch();
    };
    const auto revision = data.take("artworkRevision");
    if (!revision.isUndefined()) {
      if (!validText(revision)) return false;
      game.insert("artworkRevision", revision.toString());
    }
    const auto fields = data.take("fields");
    if (!fields.isUndefined()) {
      static const QRegularExpression name(QStringLiteral(R"(\A[A-Za-z][A-Za-z0-9_-]{0,63}\z)"));
      if (overflow && data.contains("overflow")) {
        const auto list = data.take("overflow");
        if (!list.isArray() || list.toArray().size() > MaxFields) return false;
        for (const auto &v : list.toArray()) {
          if (!name.match(v.toString()).hasMatch()) return false;
          overflow->append(v.toString());
        }
      }
      const auto map = fields.toObject();
      if (!fields.isObject() || map.size() > MaxFields) return false;
      for (auto it = map.begin(); it != map.end(); ++it) {
        const auto values = it.value().toArray();
        if (!name.match(it.key()).hasMatch() || values.isEmpty() || values.size() > (overflow ? 256 : 8))
          return false;
        for (const auto &v : values)
          if (!validText(v)) return false;
      }
      game.insert("fields", map.toVariantMap());
    }
    return data.isEmpty();
  }
  // A host provider can issue its own opaque app IDs without projecting
  // GameStream ports, codec flags or addressing onto the library.
  static bool fromProvider(const QByteArray &bytes, LibrarySnapshot &out) {
    const auto obj = QJsonDocument::fromJson(bytes).object();
    const auto id = obj["identity"].toString();
    LibrarySnapshot next;
    next.name = obj["name"].toString();
    static const QRegularExpression control(R"([\p{Cc}\p{Cf}])");
    const auto valid = [](const QString &value) {
      return value.isValidUtf16() && !value.trimmed().isEmpty() &&
             value.toUtf8().size() <= 512 && !control.match(value).hasMatch();
    };
    if (!valid(id) || !valid(next.name) || !obj["apps"].isArray() || !obj["idle"].isBool())
      return false;
    next.identity = QString::fromLatin1(id.toUtf8().toHex());
    next.idle = obj["idle"].toBool();
    QSet<QString> seen;
    QString active = "0";
    for (const auto &item : obj["apps"].toArray()) {
      const auto app = item.toObject();
      const auto key = app["id"].toString(), title = app["name"].toString();
      const bool running = app["running"].toBool();
      if (!valid(key) || !valid(title) || key == "0" || seen.contains(key) ||
          !app["running"].isBool() || (running && (active != "0" || next.idle))) return false;
      if (running) active = key;
      seen.insert(key);
      next.games.append(QVariantMap{{"appid", key}, {"name", title}, {"running", running},
                                   {"hidden", false}, {"boxart", QString()}});
    }
    next.info = {{"id", id}, {"name", next.name}, {"game", active},
                 {"sleep", obj["sleep"].toBool()}};
    out = std::move(next);
    return true;
  }
  static bool parse(QByteArray bytes, LibrarySnapshot &out) {
    LibrarySnapshot next;
    QSet<uint> ids;
    auto lines = bytes.split('\n');
    if (!lines.isEmpty() && lines.last().isEmpty())
      lines.removeLast();
    if (lines.isEmpty())
      return false;
    auto fields = [](QByteArray line) {
      if (line.endsWith('\r'))
        line.chop(1);
      return line.split(' ');
    };
    auto validHex = [](const QByteArray &s) {
      return QByteArray::fromHex(s).toHex() == s;
    };
    auto header = fields(lines.takeFirst());
    if (header.size() != 4 || header[0] != "host" || header[1].isEmpty() ||
        !validHex(header[1]) || !validHex(header[2]) ||
        (header[3] != "0" && header[3] != "1"))
      return false;
    next.idle = header[3] == "1";
    next.identity =
        QString::fromLatin1(header[1]); // path-safe, reversible UTF-8 ID
    next.name = QString::fromUtf8(QByteArray::fromHex(header[2]));
    if (lines.isEmpty())
      return false;
    auto meta = fields(lines.takeFirst());
    if ((meta.size() != 9 && meta.size() != 10) ||
        (meta.size() == 10 && meta[9] != "0" && meta[9] != "1") || meta[0] != "meta" ||
        (meta[4] != "1" && meta[4] != "0"))
      return false;
    for (int i = 1; i <= 3; ++i)
      if (QByteArray::number(meta[i].toUInt()) != meta[i])
        return false;
    if (meta[2].toUInt() == 0 || meta[2].toUInt() > 65535)
      return false;
    next.info = {{"id", QString::fromUtf8(QByteArray::fromHex(header[1]))},
                 {"name", next.name},
                 {"game", QString::fromLatin1(meta[1])},
                 {"httpsPort", meta[2].toUInt()},
                 {"codecs", meta[3].toUInt()},
                 {"sleep", meta[4] == "1"},
                 {"pairedSessionControl", meta.value(9) == "1"}};
    const QStringList keys = {"local", "remote", "ipv6", "mac"};
    for (int i = 0; i < 4; ++i) {
      if (!validHex(meta[i + 5]))
        return false;
      next.info.insert(keys[i],
                       QString::fromUtf8(QByteArray::fromHex(meta[i + 5])));
    }

    if (!lines.isEmpty() && lines.first().startsWith("fields ")) {
      const auto extra = fields(lines.takeFirst());
      QVariantMap row;
      if (extra.size() != 2 || !metadata(extra[1], row, &next.overflow) || row.size() != 1 ||
          !row.contains("fields")) return false;
      next.providerFields = row["fields"].toMap();
    }
    if (!lines.isEmpty() && lines.first().startsWith("run ")) {
      const auto run = fields(lines.takeFirst());
      if (run.size() != 2 || run[1].size() != 64 || !validHex(run[1])) return false;
      next.runStamp = QString::fromLatin1(run[1]);
    }
    for (const auto &line : lines) {
      auto f = fields(line);
      if ((f.size() != 3 && f.size() != 4) || (f[1] != "0" && f[1] != "1") || !validHex(f[2]))
        return false;
      auto id = f[0].toUInt();
      if (!id || QByteArray::number(id) != f[0] || ids.contains(id))
        return false;
      ids.insert(id);
      QVariantMap game{{"appid", QString::fromLatin1(f[0])},
                       {"name", QString::fromUtf8(QByteArray::fromHex(f[2]))},
                       {"running", f[1] == "1"},
                       {"hidden", false},
                       {"boxart", QString()}};
      if (f.size() == 4 && !metadata(f[3], game)) return false;
      next.games.append(game);
    }
    out = std::move(next);
    return true;
  }
};

} // namespace StreamingQt
