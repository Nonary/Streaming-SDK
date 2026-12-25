#pragma once
#include <QElapsedTimer>
#include <QHash>
#include <QObject>
#include <QProcess>
#include <QRegularExpression>
#include <QStringList>
#include <QTimer>
#include <QVariant>
#include <algorithm>
#include <array>
#include <cmath>
#include <functional>
#include <utility>

namespace StreamingQt {
// Owns a single disposable backend process and the only authority to consume a
// measured cell. QML never passes measured values back or writes the profile.
class CalibrationBridge final : public QObject {
  Q_OBJECT
  Q_PROPERTY(bool busy READ busy NOTIFY changed)
  Q_PROPERTY(bool stopping READ stopping NOTIFY changed)
  Q_PROPERTY(bool canProbe READ canProbe NOTIFY changed)
  Q_PROPERTY(bool bandwidthReady READ bandwidthReady NOTIFY changed)
  Q_PROPERTY(bool resultsReady READ resultsReady NOTIFY changed)
  Q_PROPERTY(QVariantMap budget READ budget NOTIFY changed)
  Q_PROPERTY(QVariantList cells READ cells NOTIFY changed)
  Q_PROPERTY(QString message READ message NOTIFY changed)
  Q_PROPERTY(QString endpoint READ endpoint NOTIFY changed)

  enum Operation { None, Bandwidth, Decoder, Verify };
  struct Selection {
    QString ep, id;
    int fps = 0, quality = 0;
    bool operator==(const Selection &other) const {
      return ep == other.ep && id == other.id && fps == other.fps &&
             quality == other.quality;
    }
  } selection;
  struct Budget {
    QString proof;
    int rate = 0, usable = 0, requested = 0, pace = 0, received = 0, expected = 0;
  } measured, pending;
  static constexpr int Limit = 16;
  static constexpr int Step = 5000;
  static constexpr int MaxRate = 3000000;
  static constexpr int FreshMs = 5 * 60 * 1000;
  static QString format(int index) {
    static const QStringList formats{"pyrowave10-444", "pyrowave-444",
                                     "pyrowave10", "pyrowave"};
    return formats[index % 4];
  }
  static bool hdr(int index) { return index % 2 == 0; }
  static bool stepped(int n) { return n >= Step && n <= MaxRate && n % Step == 0; }
  static bool fingerprint(QString s) {
    static const QRegularExpression hex("^[0-9a-f]{64}$");
    return hex.match(s).hasMatch();
  }
  QString executable, notice;
  QProcess process;
  QTimer watchdog, expiry;
  QElapsedTimer age;
  QHash<QString, QString> online;
  QByteArray output, errors;
  Operation op = None;
  bool abandoned = false, invalid = false, verified = false, complete = false;
  int chosen = -1;
  quint64 generation = 0, runningGeneration = 0;
  std::array<QVariantMap, Limit> matrix;
  std::function<bool()> launcherIdle;
  std::function<bool(QString, QVariantMap)> save;

  bool eligible() const {
    return !selection.ep.isEmpty() && !selection.id.isEmpty() &&
           (!online.contains(selection.ep) || online.value(selection.ep) == selection.id);
  }
  bool fresh() const { return !measured.proof.isEmpty() && age.isValid() && age.elapsed() < FreshMs; }
  void clearCells() {
    matrix = {};
    complete = false;
  }
  void clearBudget() {
    measured = {};
    expiry.stop();
    age.invalidate();
    clearCells();
  }
  void abandon(bool keepBudget = false) {
    ++generation;
    if (keepBudget)
      clearCells();
    else
      clearBudget();
    if (busy() && !abandoned) {
      abandoned = true;
      process.closeWriteChannel();
      watchdog.start(3000); // Native driver calls need not return promptly.
    }
  }
  void launch(Operation next, QStringList suffix = {}) {
    op = next;
    runningGeneration = generation;
    abandoned = invalid = verified = false;
    output.clear();
    errors.clear();
    pending = {};
    QStringList args{"ui-calibration-v1", next == Bandwidth ? "bandwidth" : next == Decoder ? "decoder" : "verify",
                     selection.ep, selection.id, QString::number(selection.fps)};
    watchdog.start(next == Decoder ? 180000 : next == Bandwidth ? 65000 : 10000);
    process.start(executable, args + suffix);
    emit changed();
  }
  void parseLine(const QByteArray &line) {
    const auto fields = QString::fromLatin1(line.trimmed()).split(' ');
    const auto &kind = fields[0];
    auto number = [&](int i, int min, int max) {
      bool ok = false;
      const int n = fields.at(i).toInt(&ok);
      if (!ok || n < min || n > max) {
        invalid = true;
        return min;
      }
      return n;
    };
    if (op == Bandwidth && kind == "probe" && fields.size() == 3 && pending.proof.isEmpty()) {
      notice = tr("Testing %1 Mbps at %2 Mbps packet pace…")
                   .arg(number(1, Step, MaxRate) / 1000).arg(number(2, 1, 9999));
    } else if (op == Bandwidth && kind == "budget" && fields.size() == 8 &&
               pending.proof.isEmpty() && fingerprint(fields[1])) {
      pending = {fields[1], number(2, Step, MaxRate), number(3, Step, MaxRate),
                 number(4, Step, 10000000), number(5, 1, 9999),
                 number(6, 1, 700000), number(7, 1, 700000)};
      if (!stepped(pending.usable) || !stepped(pending.rate) ||
          pending.usable > pending.rate || pending.pace * 1000 < pending.rate ||
          pending.received > pending.expected ||
          (pending.expected - pending.received) * 200 > pending.expected)
        invalid = true;
    } else if (op == Decoder && (kind == "testing" || kind == "cell") && fields.size() >= 2) {
      const auto i = number(1, 0, Limit - 1);
      if (invalid) return;
      const auto status = matrix[i].value("state").toString();
      if (kind == "testing" && fields.size() == 2 && status.isEmpty()) {
        matrix[i] = {{"state", "testing"}};
      } else if (kind == "cell" && (status.isEmpty() || status == "testing")) {
        if (fields.size() == 4 && fields[2] == "unavailable" &&
            QStringList{"hdr", "host", "budget", "decoder"}.contains(fields[3])) {
          matrix[i] = {{"state", fields[3]}};
        } else if (fields.size() == 8 && fields[2] == "measured" && status == "testing") {
          int wire = number(3, Step, measured.usable);
          int image = number(4, Step, wire);
          int tier = number(5, 0, 3), quality = number(6, 0, 2);
          bool ok = false;
          const double ms = fields[7].toDouble(&ok);
          if (!ok || !std::isfinite(ms) || ms <= 0 || !stepped(wire) || !stepped(image))
            invalid = true;
          if (!invalid)
            matrix[i] = {{"state", "measured"}, {"wire", wire}, {"image", image},
                         {"tier", tier}, {"quality", quality}, {"ms", ms}};
        } else invalid = true;
      } else invalid = true;
    } else if (op == Verify && kind == "verified" && fields.size() == 2 &&
               !verified && fields[1] == measured.proof) {
      verified = true;
    } else {
      invalid = true;
    }
  }
  void drain() {
    const auto chunk = process.readAllStandardOutput();
    if (abandoned || invalid) return;
    output += chunk;
    qsizetype end;
    while (!invalid && (end = output.indexOf('\n')) >= 0) {
      if (end > 256) { invalid = true; break; }
      auto line = output.left(end);
      output.remove(0, end + 1);
      parseLine(line);
    }
    if (output.size() > 256 || invalid) {
      invalid = true;
      process.closeWriteChannel();
      watchdog.start(3000);
    }
  }
  void finish(bool ok) {
    if (!busy()) return;
    watchdog.stop();
    drain();
    watchdog.stop();
    errors = (errors + process.readAllStandardError()).right(2048);
    auto previous = op;
    op = None;
    if (abandoned || generation != runningGeneration) {
      abandoned = false;
      emit changed();
      return;
    }
    ok = ok && !invalid && output.isEmpty() && eligible() && launcherIdle();
    bool applied = false;
    if (ok && previous == Bandwidth && !pending.proof.isEmpty()) {
      measured = pending;
      age.start();
      expiry.start(FreshMs);
      notice.clear();
    } else if (ok && previous == Decoder && fresh() &&
               std::all_of(matrix.begin(), matrix.end(), [](const auto &m) {
                 return !m.isEmpty() && m.value("state").toString() != "testing";
               })) {
      complete = std::any_of(matrix.begin(), matrix.end(), [](const auto &m) {
        return m.value("state").toString() == "measured";
      });
      notice = complete ? tr("Select a measured cell to save its settings.")
                        : tr("No decoder format completed a usable measurement.");
    } else if (ok && previous == Verify && verified && fresh() && complete && chosen >= 0) {
      static const int widths[]{3840, 2560, 1920, 1280};
      static const int heights[]{2160, 1440, 1080, 720};
      const int i = chosen;
      QVariantMap profile{{"width", widths[i / 4]}, {"height", heights[i / 4]},
                          {"fps", selection.fps}, {"codec", format(i)}, {"hdr", hdr(i)},
                          // A positive manual bitrate disables auto; transport
                          // expects the total wire allowance, not image alone.
                          {"kbps", matrix[i].value("wire")}, {"pace", measured.pace}};
      applied = save(selection.ep, profile);
      if (applied) clearBudget();
      notice = applied ? tr("PyroWave profile saved.") : tr("Could not save the video profile.");
    } else {
      clearBudget();
      notice = errors.isEmpty() ? tr("Calibration failed or is no longer current. Test bandwidth again.")
                                : QString::fromUtf8(errors).trimmed();
    }
    chosen = -1;
    emit changed();
    if (applied) emit profileApplied(selection.ep);
  }

public:
  CalibrationBridge(QString program, std::function<bool()> idle,
                    std::function<bool(QString, QVariantMap)> commit)
      : executable(std::move(program)), launcherIdle(std::move(idle)), save(std::move(commit)) {
    watchdog.setSingleShot(true);
    expiry.setSingleShot(true);
    connect(&watchdog, &QTimer::timeout, this, [this] { process.kill(); });
    connect(&expiry, &QTimer::timeout, this, [this] {
      notice = tr("Measurement expired. Test bandwidth again.");
      abandon();
      emit changed();
    });
    connect(&process, &QProcess::readyReadStandardOutput, this, [this] { drain(); emit changed(); });
    connect(&process, &QProcess::readyReadStandardError, this, [this] {
      errors = (errors + process.readAllStandardError()).right(2048);
    });
    connect(&process, &QProcess::finished, this, [this](int code, QProcess::ExitStatus status) {
      finish(code == 0 && status == QProcess::NormalExit);
    });
    connect(&process, &QProcess::errorOccurred, this, [this](QProcess::ProcessError e) {
      if (e == QProcess::FailedToStart) { errors = process.errorString().toUtf8(); finish(false); }
    });
  }
  bool busy() const { return op != None; }
  bool stopping() const { return busy() && abandoned; }
  bool canProbe() const {
    return !busy() && eligible() && launcherIdle() && selection.fps >= 10 &&
           selection.fps <= 500 && selection.quality >= 0 && selection.quality <= 3;
  }
  bool bandwidthReady() const { return !busy() && eligible() && fresh(); }
  bool resultsReady() const { return bandwidthReady() && complete; }
  QString message() const { return notice; }
  QString endpoint() const { return selection.ep; }
  QVariantMap budget() const {
    if (!fresh()) return {};
    return {{"rate", measured.rate}, {"usable", measured.usable}, {"target", measured.requested},
            {"pace", measured.pace}, {"received", measured.received}, {"expected", measured.expected}};
  }
  QVariantList cells() const {
    QVariantList result;
    for (const auto &entry : matrix) result.append(entry);
    return result;
  }
  Q_INVOKABLE void configure(QString ep, QString id, int fps, int quality) {
    Selection next{ep, id, fps, quality};
    if (selection == next) return;
    abandon();
    selection = next;
    notice.clear();
    emit changed();
  }
  void availability(const QString &ep, const QString &state, const QString &id) {
    online[ep] = state == "paired" ? id : QString{};
    if (selection.ep == ep) {
      if (!eligible()) {
        abandon();
        notice = tr("The selected paired PC is no longer available. Test bandwidth again when it returns.");
      }
      emit changed();
    }
  }
  Q_INVOKABLE bool testBandwidth() {
    if (!canProbe()) return false;
    clearBudget();
    notice = tr("Authenticating the selected PC…");
    launch(Bandwidth, {QString::number(selection.quality)});
    return true;
  }
  Q_INVOKABLE bool testDecoder() {
    if (!bandwidthReady() || !launcherIdle()) return false;
    clearCells();
    notice = tr("Measuring local decoder service time…");
    launch(Decoder, {QString::number(selection.quality), measured.proof, QString::number(measured.usable)});
    return true;
  }
  Q_INVOKABLE bool apply(int i) {
    if (!resultsReady() || !launcherIdle() || i < 0 || i >= Limit ||
        matrix[i].value("state").toString() != "measured") return false;
    chosen = i;
    notice = tr("Rechecking the paired PC before saving…");
    launch(Verify, {measured.proof, format(i) + (hdr(i) ? "-hdr" : "")});
    return true;
  }
  Q_INVOKABLE void stop() {
    if (!busy()) return;
    abandon(op == Decoder);
    notice = tr("Test stopped. No profile was changed.");
    emit changed();
  }
  Q_INVOKABLE void back() {
    if (busy()) return;
    clearCells();
    notice.clear();
    emit changed();
  }
  Q_INVOKABLE void closeWizard() { configure({}, {}, 0, 0); }

signals:
  void changed();
  void profileApplied(QString endpoint);
};

} // namespace StreamingQt
