#pragma once

#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QProcess>
#include <QSet>
#include <QSettings>
#include <QTimer>

namespace StreamingQt {

// The companion owns trust, version selection and the durable schedule.
// Never invoke a shell or let a scene supply a feed, filename or key.
class CoreUpdates final : public QObject {
  Q_OBJECT
  Q_PROPERTY(QVariantMap report READ report NOTIFY reportChanged)
  Q_PROPERTY(QString operation READ operation NOTIFY changed)
  Q_PROPERTY(QString error READ error NOTIFY changed)
  Q_PROPERTY(QStringList selections READ selections NOTIFY changed)

public:
  explicit CoreUpdates(const QString &backend, QObject *parent = nullptr)
      : QObject(parent), program(backend) {
    worker.setStandardErrorFile(QProcess::nullDevice());
    worker.setStandardInputFile(QProcess::nullDevice());
    connect(&worker, &QProcess::readyReadStandardOutput, this, [this] {
      if (worker.bytesAvailable() > maxReply)
        worker.kill();
    });
    connect(&worker, &QProcess::errorOccurred, this, [this](auto reason) {
      if (reason == QProcess::FailedToStart)
        finish(tr("Could not start the module update service. Check the installation."));
    });
    connect(&worker, &QProcess::finished, this, [this](int code, auto status) {
      const auto bytes = worker.readAllStandardOutput();
      if (code || status != QProcess::NormalExit || bytes.size() > maxReply) {
        finish(tr("Core update request failed. Check the configured sources and try again."));
        return;
      }
      const auto reply = QJsonDocument::fromJson(bytes).object();
      if (!valid(reply)) {
        finish(tr("The update service returned an incompatible report."));
        return;
      }
      const auto next = reply.toVariantMap();
      // Previously selected releases belong to the previous channel.
      if (next.value("channel") != snapshot.value("channel"))
        modified.clear();
      if (next != snapshot) {
        snapshot = next;
        emit reportChanged();
      }
      for (const auto row : reply["modules"].toArray()) {
        const auto item = row.toObject();
        if (item["changed"].toBool()) {
          const auto id = item["id"].toString();
          if (!modified.contains(id))
            modified.append(id);
        }
      }
      const bool enabled = (pending == "policy" || pending == "channel") &&
                           reply["mode"].toString() != "off";
      finish({});
      if (enabled)
        run("tick");
    });
    connect(&clock, &QTimer::timeout, this, [this] {
      if (snapshot.isEmpty() || snapshot.value("mode") != "off")
        run("tick");
    });
  }

  ~CoreUpdates() override {
    worker.disconnect(this);
    if (worker.state() != QProcess::NotRunning) {
      worker.kill();
      worker.waitForFinished(1000);
    }
  }

  void start() {
    clock.start(60000);
    run("tick");
  }

  QVariantMap report() const { return snapshot; }
  QString operation() const { return pending; }
  QString error() const { return failure; }
  QStringList selections() const { return modified; }

  Q_INVOKABLE bool run(const QString &action, const QString &argument = {}) {
    if (!pending.isEmpty())
      return false;
    if (action == "policy") {
      if (!mode(argument))
        return false;
    } else if (action == "channel") {
      if (!channel(snapshot.value("channel").toString()) || !channel(argument))
        return false;
    } else if (action == "approve") {
      bool found = false;
      for (const auto &row : snapshot.value("modules").toList()) {
        const auto item = row.toMap();
        if (!argument.isEmpty() && item.value("configured").toBool() &&
            item.value("approval").toString() == argument)
          found = true;
      }
      if (!found) return false;
    } else if (action == "check" || action == "update" || action == "rollback") {
      bool found = false;
      for (const auto &row : snapshot.value("modules").toList()) {
        const auto item = row.toMap();
        if (item.value("configured").toBool() &&
            (argument.isEmpty() || argument == item.value("id").toString()) &&
            (action != "rollback" || (!argument.isEmpty() && item.value("can_rollback").toBool())))
          found = true;
      }
      if (!found)
        return false;
    } else if ((action != "status" && action != "tick") || !argument.isEmpty()) {
      return false;
    }
    pending = action;
    failure.clear();
    emit changed();
    QStringList args{"modules", "updater", action};
    if (!argument.isEmpty())
      args.append(argument);
    worker.start(program, args);
    return true;
  }

signals:
  void changed();
  void reportChanged();

private:
  static constexpr int maxReply = 1024 * 1024;
  QString program, pending, failure;
  QStringList modified;
  QVariantMap snapshot;
  QProcess worker;
  QTimer clock;

  void finish(const QString &message) {
    pending.clear();
    failure = message;
    emit changed();
  }

  static bool mode(const QString &value) {
    return value == "off" || value == "check" || value == "install";
  }

  static bool channel(const QString &value) {
    return value == "stable" || value == "pre-release";
  }

  static bool valid(const QJsonObject &reply) {
    // Older backends omit the channel. Operator-managed feeds report null.
    const auto source = reply["channel"];
    if ((!source.isNull() && !source.isUndefined() && !channel(source.toString())) ||
        !mode(reply["mode"].toString()) || !reply["modules"].isArray())
      return false;
    QSet<QString> ids;
    for (const auto value : reply["modules"].toArray()) {
      const auto row = value.toObject();
      const auto id = row["id"].toString();
      if (id.isEmpty() || ids.contains(id) || !row["configured"].isBool() ||
          !row["can_rollback"].isBool() || row["selected"].toString().isEmpty() ||
          row["bundled"].toString().isEmpty() ||
          !(row["available"].isNull() || row["available"].isString()) ||
          !(row["error"].isNull() || row["error"].isString()))
        return false;
      ids.insert(id);
    }
    return true;
  }
};

} // namespace StreamingQt
