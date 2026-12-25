#pragma once
#include "endpoint.h"
#include <QBuffer>
#include <QCryptographicHash>
#include <QDir>
#include <QFileInfo>
#include <QHash>
#include <QImageReader>
#include <QProcess>
#include <QQueue>
#include <QSaveFile>
#include <QSet>
#include <QStandardPaths>
#include <QTimer>
#include <QUrl>
#include <QVariantList>
#include <utility>

namespace StreamingQt {
// Cache only validated thumbnails under the authenticated library identity.
// Fetch one at a time, with at most 64 cache misses per library visit.
class Artwork : public QObject {
  Q_OBJECT
  static constexpr int MaxBytes = 8 * 1024 * 1024;
  const QString executable, cacheRoot;
  const bool provider = hasHostProvider(executable);
  QQueue<QString> waiting;
  QSet<QString> requested;
  QHash<QString, QString> revisions;
  QProcess *active = nullptr;
  QString host, identity, directory;
  int budget = 0;

  static QString cacheLocation() {
    const auto root = QStandardPaths::writableLocation(QStandardPaths::CacheLocation);
    return root.isEmpty() ? QString() : QDir(root).filePath("box-art/v1");
  }
  QString pathFor(const QString &id) const {
    if (directory.isEmpty() || id.isEmpty()) return {};
    QString key = id;
    if (provider)
      key = QString::fromLatin1(QCryptographicHash::hash(id.toUtf8(), QCryptographicHash::Sha256).toHex());
    else if (!id.toUInt() || QString::number(id.toUInt()) != id)
      return {};
    return QDir(directory).filePath(key + revisions.value(id) + ".png");
  }

public:
  explicit Artwork(QString program, QString root = cacheLocation())
      : executable(std::move(program)), cacheRoot(std::move(root)) {}

  Q_INVOKABLE void reset(QString endpoint, QString id) {
    waiting.clear();
    requested.clear();
    revisions.clear();
    if (active) {
      active->disconnect(this);
      active->kill();
      active->deleteLater();
      active = nullptr;
    }
    host = std::move(endpoint);
    identity = std::move(id);
    budget = 64;
    // Hash the identity to avoid path components controlled by the host and
    // Windows pathname length limits. An address change doesn't evict artwork.
    directory = host.isEmpty() || identity.isEmpty() || cacheRoot.isEmpty() ? QString()
        : QDir(cacheRoot).filePath(QString::fromLatin1(
              QCryptographicHash::hash(identity.toUtf8(), QCryptographicHash::Sha256).toHex()));
  }
  // Apply a complete snapshot before checking the cache on initial load and
  // refresh. The provider's opaque revision is never used as a path component.
  Q_INVOKABLE void setRevisions(const QVariantList &games) {
    QHash<QString, QString> next;
    for (const auto &entry : games) {
      const auto game = entry.toMap();
      const auto revision = game.value("artworkRevision").toString();
      if (!revision.isEmpty()) {
        const auto hash = QCryptographicHash::hash(revision.toUtf8(), QCryptographicHash::Sha256);
        next.insert(game.value("appid").toString(), "-" + QString::fromLatin1(hash.toHex().left(32)));
      }
    }
    requested.removeIf([&](const QString &id) {
      if (revisions.value(id) == next.value(id)) return false;
      // Only queued work can be refunded. A started request consumed its slot.
      budget += waiting.removeAll(id);
      return true;
    });
    revisions.swap(next);
  }
  Q_INVOKABLE QString cached(const QString &id) const {
    const auto path = pathFor(id);
    if (path.isEmpty()) return {};
    const QFileInfo file(path);
    if (!file.isFile() || file.size() <= 0 || file.size() > MaxBytes) return {};
    QImageReader reader(path, "png");
    const auto size = reader.size();
    if (!size.isValid() || size.isEmpty() || size.width() > 365 || size.height() > 507)
      return {};
    return QUrl::fromLocalFile(path).toString();
  }
  Q_INVOKABLE void queue(const QString &id) {
    if (!budget || requested.contains(id) || pathFor(id).isEmpty() || !cached(id).isEmpty())
      return;
    --budget;
    requested.insert(id);
    waiting.enqueue(id);
    next();
  }
  static QImage thumbnail(QByteArray data) {
    if (data.size() > MaxBytes) return {};
    QBuffer buffer(&data);
    buffer.open(QIODevice::ReadOnly);
    QImageReader reader(&buffer);
    const auto format = reader.format();
    if (format != "png" && format != "jpeg") return {};
    const auto size = reader.size();
    if (!size.isValid() || size.isEmpty() || size.width() > 4096 ||
        size.height() > 4096 || qint64(size.width()) * size.height() > MaxBytes)
      return {};
    reader.setScaledSize(size.scaled(365, 507, Qt::KeepAspectRatio));
    return reader.read();
  }

private:
  void next() {
    if (active || waiting.isEmpty()) return;
    const auto id = waiting.dequeue();
    auto process = new QProcess(this);
    active = process;
    const auto path = pathFor(id);
    auto finish = [this, process, id, path](bool ok) {
      if (active != process) return;
      active = nullptr;
      if (ok && path == pathFor(id)) {
        const auto image = thumbnail(process->readAllStandardOutput());
        if (!image.isNull() && QDir().mkpath(QFileInfo(path).absolutePath())) {
          QSaveFile file(path);
          if (file.open(QIODevice::WriteOnly) && image.save(&file, "PNG") && file.commit())
            emit ready(id, QUrl::fromLocalFile(path).toString());
        }
      }
      process->deleteLater();
      QTimer::singleShot(0, this, [this] { next(); });
    };
    connect(process, &QProcess::finished, this, [finish](int code, QProcess::ExitStatus status) {
      finish(code == 0 && status == QProcess::NormalExit);
    });
    connect(process, &QProcess::errorOccurred, this, [finish](auto error) {
      if (error == QProcess::FailedToStart) finish(false);
    });
    process->start(executable, {"ui-cover-v2", host, id, identity});
    QTimer::singleShot(10000, process, [process] {
      if (process->state() != QProcess::NotRunning) process->kill();
    });
  }

signals:
  void ready(QString id, QString url);
};

} // namespace StreamingQt
