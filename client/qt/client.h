#pragma once
#include "endpoint.h"
#include "launcherplugins.h"
#include "library.h"
#include "calibrationbridge.h"
#include <QCoreApplication>
#include <QDir>
#include <QHostAddress>
#include <QProcess>
#include <QRegularExpression>
#include <QUdpSocket>
#include <QUrl>
#include <utility>

namespace StreamingQt {
class ClientBridge : public QObject {
  Q_OBJECT
  Q_PROPERTY(CalibrationBridge *calibration READ calibration CONSTANT)
  Q_PROPERTY(LauncherPlugins *plugins READ plugins CONSTANT)
  Q_PROPERTY(QStringList activePluginIds READ activePluginIds NOTIFY activePluginIdsChanged)
  Q_PROPERTY(QStringList activePluginNames READ activePluginNames NOTIFY activePluginNamesChanged)
  Q_PROPERTY(QVariantMap activePluginRevisions READ activePluginRevisions NOTIFY activePluginRevisionsChanged)
  const QString executable, exportDirectory;
  const bool provider = hasHostProvider(executable);
  LauncherPlugins pluginManager;
  QProcess child, exporter, poller;
  CalibrationBridge calibrationWorker;
  QString checking;
  QString task;
  QByteArray output, stderrTail;
  LibrarySnapshot library;
  QString endpointOfLibrary, launching;
  bool connected = false, exitRequested = false;
  bool restoring = false, cancelled = false;
  struct PluginReport {
    QStringList ids, names; // aligned, in the order reported by this stream
    QVariantMap revisions;  // id -> exact package/config revision, not a path
  } activePlugins, pendingPlugins;
  bool receivedPluginReport = false, discardStreamLine = false;

  void setActivePlugins(PluginReport next) {
    const bool ids = activePlugins.ids != next.ids;
    const bool names = activePlugins.names != next.names;
    const bool revisions = activePlugins.revisions != next.revisions;
    activePlugins = std::move(next);
    if (ids)
      emit activePluginIdsChanged();
    if (names)
      emit activePluginNamesChanged();
    if (revisions)
      emit activePluginRevisionsChanged();
  }
  void readPluginReport(const QByteArray &json) {
    // One immutable report from *this* stream before its live marker. A newer
    // install can have the same id but different bytes, settings or publisher.
    pendingPlugins = {};
    if (receivedPluginReport)
      return;
    receivedPluginReport = true;
    const auto doc = QJsonDocument::fromJson(json);
    if (!doc.isArray())
      return;
    PluginReport next;
    for (const auto item : doc.array()) {
      const auto row = item.toObject();
      const auto id = row["id"].toString(),
                 revision = row["revision"].toString(),
                 name = row["name"].toString();
      static const QRegularExpression controls(
          QStringLiteral("[\\p{Cc}\\x{061c}\\x{200e}\\x{200f}\\x{2028}-\\x{"
                         "202e}\\x{2066}-\\x{2069}]"));
      if (row.size() != 3 || !PluginWire::id(id) || id == "core" ||
          id.startsWith("core.") || !PluginWire::fingerprint(revision) ||
          name.trimmed().isEmpty() || name.toUtf8().size() > 128 ||
          controls.match(name).hasMatch() || next.revisions.contains(id))
        return;
      next.ids << id;
      next.names << name;
      next.revisions.insert(id, revision);
    }
    pendingPlugins = std::move(next);
  }
  bool logsVideo() const { return task == "stream" || task == "demo-video"; }
  void readOutput() {
    const auto bytes = child.readAllStandardOutput();
    if (logsVideo()) emit videoOutput("stdout", bytes);
    output += bytes;
    if (task != "stream")
      return;
    qsizetype end;
    while ((end = output.indexOf('\n')) >= 0) {
      if (discardStreamLine || end > 4096) {
        if (!connected && !discardStreamLine &&
            output.startsWith("ui-plugins "))
          readPluginReport({});
        output.remove(0, end + 1);
        discardStreamLine = false;
        continue;
      }
      const auto line = output.left(end).trimmed();
      output.remove(0, end + 1);
      if (!connected && line.startsWith("ui-plugins "))
        readPluginReport(line.mid(11));
      if (!connected && line.startsWith("ui-fields ")) {
        QVariantMap row;
        if (LibrarySnapshot::metadata(line.mid(10), row) && row.contains("fields"))
          emit startFields(row["fields"].toMap());
      }
      if (!connected && line.startsWith("ui-warning "))
        emit launchWarning(QString::fromLatin1(line.mid(11, 32)));
      if (line.startsWith("ui-stage "))
        emit stageChanged(QString::fromUtf8(line.mid(9, 120)));
      if (line == "ui-disconnect-and-exit")
        exitRequested = true;
      if (!connected && line == "live media connection started") {
        connected = true;
        setActivePlugins(pendingPlugins);
        emit appConnected(launching);
        emit streamConnected();
      }
    }
    if (output.size() > 4096) {
      if (!connected && !discardStreamLine && output.startsWith("ui-plugins ")) readPluginReport({});
      output.clear(); discardStreamLine = true;
    }
  }
  void readError(bool finished = false) {
    const auto bytes = child.readAllStandardError();
    if (logsVideo()) emit videoOutput("stderr", bytes);
    stderrTail += bytes;
    while (!stderrTail.isEmpty()) {
      auto end = stderrTail.indexOf('\n');
      if (end < 0 && !finished && stderrTail.size() < 8192)
        return;
      if (end < 0)
        end = stderrTail.size();
      auto line = QString::fromUtf8(stderrTail.left(end)).trimmed();
      stderrTail.remove(0, end + 1);
      if (task == "pair") {
        static const QRegularExpression prompt(
            "^Enter PIN ([0-9]{4}) on the verified host now");
        const auto match = prompt.match(line);
        if (match.hasMatch()) {
          emit pairingPin(match.captured(1));
          continue;
        }
      }
      if (task == "stream" && line.startsWith("incident ")) {
        const auto row = QJsonDocument::fromJson(line.mid(9).toUtf8()).object();
        const auto messageText = row["message"].toString(), reason = row["reason"].toString(), outcome = row["outcome"].toString();
        if (!messageText.isEmpty() && !reason.isEmpty() && !outcome.isEmpty()) {
          emit message(tr("%1: %2. %3").arg(messageText, reason, outcome).right(2000));
          continue;
        }
      }
      if (!line.isEmpty())
        emit message(line.right(2000));
    }
  }

public:
  explicit ClientBridge(QString program, QString diagnostics = {})
      : executable(std::move(program)), exportDirectory(std::move(diagnostics)),
        pluginManager(executable),
        calibrationWorker(executable,
                          [this] { return child.state() == QProcess::NotRunning; },
                          [this](QString ep, QVariantMap fields) {
                            return saveCalibration(ep, std::move(fields));
                          }) {
    connect(this, &ClientBridge::availability, &calibrationWorker, &CalibrationBridge::availability);
    connect(&poller, &QProcess::finished, this,
            [this](int code, QProcess::ExitStatus st) {
              const auto ep = checking;
              checking.clear();
              auto fields = poller.readAllStandardOutput().trimmed().split(' ');
              poller.readAllStandardError();
              bool ok =
                  code == 0 && st == QProcess::NormalExit && fields.size() == 2;
              emit availability(ep,
                                ok ? QString::fromLatin1(fields[0])
                                   : QStringLiteral("unavailable"),
                                ok ? QString::fromLatin1(fields[1])
                                   : QString());
            });
    connect(&poller, &QProcess::errorOccurred, this, [this](auto e) {
      if (e == QProcess::FailedToStart) {
        auto ep = checking;
        checking.clear();
        emit availability(ep, "unavailable", {});
      }
    });
    connect(&exporter, &QProcess::finished, this,
            [this](int code, QProcess::ExitStatus status) {
              bool ok = code == 0 && status == QProcess::NormalExit;
              auto output = ok ? exporter.readAllStandardOutput()
                               : exporter.readAllStandardError();
              emit exported(ok,
                            QString::fromUtf8(output).trimmed().right(2000));
            });
    connect(&exporter, &QProcess::errorOccurred, this, [this](auto e) {
      if (e == QProcess::FailedToStart)
        emit exported(false, exporter.errorString());
    });
    connect(&child, &QProcess::readyReadStandardOutput, this,
            &ClientBridge::readOutput);
    connect(&child, &QProcess::readyReadStandardError, this,
            [this] { readError(); });
    connect(&child, &QProcess::errorOccurred, this, [this](auto e) {
      if (e == QProcess::FailedToStart) {
        if (logsVideo()) emit videoFinished("failed to start: " + child.errorString().toUtf8());
        emit message(child.errorString());
        emit done(false);
      }
    });
    connect(
        &child, &QProcess::finished, this,
        [this](int code, QProcess::ExitStatus st) {
          readOutput();
          readError(true);
          if (logsVideo())
            emit videoFinished(QByteArray(st == QProcess::NormalExit ? "normal exit, code=" : "crash exit, code=") + QByteArray::number(code));
          bool ok = !code && st == QProcess::NormalExit;
          if (task == "ui-operation-v1") {
            const auto doc = QJsonDocument::fromJson(output);
            ok = ok && !cancelled && doc.isObject();
            if (ok) emit operationReply(doc.object().toVariantMap());
            output.clear();
          }
          if (ok && (task == "ui-library-v3" || task == "refresh-library")) {
            const bool refresh = task == "refresh-library";
            LibrarySnapshot next;
            ok = provider && output.trimmed().startsWith('{')
                     ? LibrarySnapshot::fromProvider(output, next)
                     : LibrarySnapshot::parse(output, next);
            const auto expected = refresh ? library.identity
                : restoring ? restoreIdentity()
                            : QString();
            if (ok && (refresh || restoring) && next.identity != expected) {
              ok = false;
              emit message(tr("The selected identity is no longer available "
                              "at this address."));
            } else if (ok) {
              library = std::move(next);
              const auto selected = libraryLoaded(endpointOfLibrary);
              emit snapshot(library.name, library.games, selected);
            } else
              emit message(tr("Invalid authenticated library response."));
          } else if (ok && !logsVideo() && !output.trimmed().isEmpty())
            emit message(QString::fromUtf8(output).trimmed());
          if (cancelled && task == "pair")
            emit message(
                tr("Stopped waiting for pairing. Do not enter the old PIN."));
          if (task == "stream") setActivePlugins({});
          emit done(ok);
        });
  }
  Q_INVOKABLE bool viewerConnected() const { return connected; }
  QStringList activePluginIds() const { return activePlugins.ids; }
  QStringList activePluginNames() const { return activePlugins.names; }
  QVariantMap activePluginRevisions() const { return activePlugins.revisions; }
  LauncherPlugins *plugins() { return &pluginManager; }
  CalibrationBridge *calibration() { return &calibrationWorker; }
  Q_INVOKABLE bool exitingViewer() const { return exitRequested; }
  Q_INVOKABLE bool checkAddress(QString ep) {
    if (!validEndpoint(ep) || !checking.isEmpty() ||
        child.state() != QProcess::NotRunning)
      return false;
    checking = ep;
    poller.start(executable, {"ui-status-v1", ep});
    return true;
  }
  Q_INVOKABLE QString diagnosticsDir() const { return exportDirectory; }
  Q_INVOKABLE QUrl diagnosticsFolder() const {
    auto path = diagnosticsDir();
    return !path.isEmpty() && QDir(path).exists() ? QUrl::fromLocalFile(path)
                                                  : QUrl();
  }
  Q_INVOKABLE bool exportLatest() {
    auto path = diagnosticsDir();
    if (path.isEmpty() || child.state() != QProcess::NotRunning ||
        exporter.state() != QProcess::NotRunning)
      return false;
    exporter.start(executable, {"export-vrr", path});
    return true;
  }

protected:
  // Storage belongs to the embedding application. A missing identity cannot
  // authorize a restore, and calibration reports success only after a save.
  virtual QString restoreIdentity() const { return {}; }
  virtual QString libraryLoaded(const QString &) { return {}; }
  virtual bool saveCalibration(const QString &, QVariantMap) { return false; }
  bool idle() const { return child.state() == QProcess::NotRunning; }
  QString endpointKey(const QString &endpoint) const {
    if (provider && providerAddress(endpoint))
      return "provider-" + QString::fromLatin1(endpoint.toUtf8().toHex());
    auto parts = endpoint.trimmed().split(':');
    bool ok = true;
    auto port = parts.size() == 2 ? parts[1].toUShort(&ok) : 47989;
    QHostAddress ip(parts[0]);
    if (parts.size() > 2 || !ok || !port ||
        ip.protocol() != QAbstractSocket::IPv4Protocol)
      return {};
    return ip.toString() + "-" + QString::number(port);
  }
  static bool wakeMac(QString mac) {
    static const QRegularExpression pattern(
        "^(?:[0-9a-fA-F]{2}:){5}[0-9a-fA-F]{2}$");
    if (!pattern.match(mac).hasMatch())
      return false;
    auto bytes = QByteArray::fromHex(mac.remove(':').toLatin1());
    if (bytes == QByteArray(6, '\0') || (bytes.at(0) & 1))
      return false;
    auto packet = QByteArray(6, char(0xff)) + bytes.repeated(16);
    QUdpSocket sock;
    return sock.writeDatagram(packet, QHostAddress::Broadcast, 9) ==
           packet.size();
  }

public:
  const LibrarySnapshot &librarySnapshot() const { return library; }
  Q_INVOKABLE bool idleLibrary() const { return library.idle; }
  Q_INVOKABLE QString libraryIdentity() const { return library.identity; }
  Q_INVOKABLE void disconnectLocal() {
    if (task == "stream" && child.state() != QProcess::NotRunning)
      child.closeWriteChannel();
  }
  Q_INVOKABLE void cancelPair() {
    if (task == "pair" && child.state() != QProcess::NotRunning) {
      cancelled = true;
      child.kill();
    }
  }
  Q_INVOKABLE bool validEndpoint(QString ep) const {
    return !ep.isEmpty() && !endpointKey(ep).isEmpty();
  }
  Q_INVOKABLE QStringList serverFieldOverflow() const { return library.overflow; }
  Q_INVOKABLE QVariantMap serverFields() const { return library.providerFields; }
  Q_INVOKABLE void cancelPeerOperation() {
    if (task == "ui-operation-v1" && child.state() != QProcess::NotRunning) {
      cancelled = true;
      child.kill();
    }
  }
  Q_INVOKABLE bool peerOperation(QString endpoint, QVariantMap call) {
    if (endpoint != endpointOfLibrary || library.identity.isEmpty() ||
        calibrationWorker.busy() || child.state() != QProcess::NotRunning)
      return false;
    const auto data = QJsonDocument::fromVariant(call).toJson(QJsonDocument::Compact);
    if (data.size() > 2200000) return false;
    output.clear();
    stderrTail.clear();
    cancelled = false;
    task = "ui-operation-v1";
    child.start(executable, {task, endpoint, library.identity});
    child.write(data);
    child.closeWriteChannel();
    return true;
  }
  Q_INVOKABLE bool run(QString cmd, QString endpoint, QStringList args) {
    return runWithFields(cmd, endpoint, args, {});
  }
  Q_INVOKABLE bool runWithFields(QString cmd, QString endpoint, QStringList args,
                                 QVariantMap invocation) {
    if (cmd != "stream" && !invocation.isEmpty()) return false;
    // The demo is local-only: no host, pairing, library, or endpoint setting.
    if (cmd == "demo-video") {
      if (!endpoint.isEmpty() || calibrationWorker.busy() || child.state() != QProcess::NotRunning)
        return false;
      task = cmd;
      emit videoStarting();
      output.clear();
      stderrTail.clear();
      child.start(executable, QStringList{cmd} + args);
      return true;
    }
    if (calibrationWorker.busy() || child.state() != QProcess::NotRunning ||
        !QStringList{"probe", "pair", "ui-library-v3", "restore-library",
                     "sleep", "test-network", "stream", "ui-quit-session-v1",
                     "refresh-library"}
             .contains(cmd))
      return false;
    cancelled = false;
    restoring = (cmd == "restore-library");
    if (restoring)
      cmd = "ui-library-v3";
    if (cmd == "ui-library-v3") {
      library = {};
      endpointOfLibrary = endpoint;
    }
    if (cmd == "refresh-library" &&
        (endpoint != endpointOfLibrary || library.identity.isEmpty() || !args.isEmpty()))
      return false;
    if (cmd == "sleep") {
      if (endpoint != endpointOfLibrary || library.identity.isEmpty() ||
          !library.info.value("sleep").toBool() || !args.isEmpty())
        return false;
      args.append(library.identity);
    }
    if (cmd == "ui-quit-session-v1") {
      if (endpoint != endpointOfLibrary || library.identity.isEmpty() ||
          args.size() != 1 ||
          args.first() != library.info.value("game").toString())
        return false;
      args.append(library.identity);
    }
    if (cmd == "stream") {
      if (library.identity.isEmpty() || endpoint != endpointOfLibrary ||
          args.isEmpty())
        return false;
      if (invocation.contains("run")) return false;
      for (const auto &arg : args)
        if (arg.startsWith("--invocation=")) return false;
      if (!library.runStamp.isEmpty() && args.first() == library.info.value("game").toString())
        invocation["run"] = library.runStamp;
      if (!invocation.isEmpty()) {
        auto data = QJsonDocument::fromVariant(invocation).toJson(QJsonDocument::Compact).toHex();
        if (data.size() > 16370) return false;
        args.append("--invocation=" + QString::fromLatin1(data));
      }
      emit videoStarting();
      launching = args.first();
      connected = false;
      exitRequested = false;
      receivedPluginReport = discardStreamLine = false;
      pendingPlugins = {};
      setActivePlugins({});
      args.append("--library-host=" + library.identity);
      args.append("--launcher-pipe");
      args.append(pluginManager.streamArgs());
    }
    output.clear();
    stderrTail.clear();
    task = cmd;
    emit endpointUsed(endpoint);
    const auto command = cmd == "pair" ? QStringLiteral("ui-pair-v1")
        : cmd == "refresh-library" ? QStringLiteral("ui-library-v3") : cmd;
    child.start(executable, QStringList{command, endpoint} + args);
    return true;
  }
signals:
  void endpointUsed(QString endpoint);
  void appConnected(QString id);
  // These signals carry only stream/demo output. Other commands may contain
  // pairing credentials or private library data and must never be logged.
  void videoStarting();
  void videoOutput(QByteArray channel, QByteArray bytes);
  void videoFinished(QByteArray reason);
  void activePluginIdsChanged();
  void activePluginNamesChanged();
  void activePluginRevisionsChanged();
  void availability(QString ep, QString state, QString identity);
  void exported(bool ok, QString result);
  void pairingPin(QString pin);
  void snapshot(QString name, QVariantList games, QString selected);
  void launchWarning(QString code);
  void startFields(QVariantMap fields);
  void operationReply(QVariantMap reply);
  void stageChanged(QString stage);
  void streamConnected();
  void message(QString text);
  void done(bool ok);
};

} // namespace StreamingQt
