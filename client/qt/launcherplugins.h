#pragma once
#include "generationpath.h"
#include "closingprocesses.h"
#include "pluginsandbox.h"
#include <QDir>
#include <QUrl>
#include <QStandardPaths>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QObject>
#include <QProcess>
#include <QRegularExpression>
#include <QSet>
#include <QStringList>
#include <QTimer>
#include <QVariant>
#include <cmath>
#include <utility>

namespace StreamingQt {
// The companion owns all store, trust, network and configuration decisions. The
// launcher publishes only complete snapshots received over its private child
// pipe; progress and failed/incomplete replies never edit inventory in place.
namespace PluginWire {
inline bool id(const QString &v) {
  static const QRegularExpression pattern(
      QStringLiteral("\\A[a-z][a-z0-9.-]{0,63}\\z"));
  return pattern.match(v).hasMatch();
}
inline bool fingerprint(const QString &v) {
  static const QRegularExpression pattern(QStringLiteral("\\A[0-9a-f]{64}\\z"));
  return pattern.match(v).hasMatch();
}
inline bool fields(const QJsonObject &o, QJsonValue::Type type,
                   std::initializer_list<const char *> names) {
  for (auto name : names)
    if (o.value(QLatin1String(name)).type() != type)
      return false;
  return true;
}
inline bool strings(const QJsonValue &v) {
  if (!v.isArray())
    return false;
  for (const auto s : v.toArray())
    if (!s.isString())
      return false;
  return true;
}
inline bool integer(const QJsonValue &v) {
  return v.isDouble() && std::isfinite(v.toDouble()) &&
         std::trunc(v.toDouble()) == v.toDouble();
}
inline bool repository(const QJsonObject &o) {
  return fields(o, QJsonValue::String,
                {"address", "name", "description", "fingerprint", "status"}) &&
         !o["address"].toString().isEmpty() &&
         fingerprint(o["fingerprint"].toString()) && o["official"].isBool() &&
         integer(o["serial"]) && o["serial"].toDouble() >= 0 &&
         integer(o["pluginCount"]) && o["pluginCount"].toDouble() >= 0;
}
inline bool plugin(const QJsonObject &o) {
  if (!fields(o, QJsonValue::String,
              {"id", "name", "description", "details", "publisher", "version",
               "icon", "category", "contract", "min_version", "sha256", "repo",
               "repoName", "reason", "reasonCode", "status", "packageStatus",
               "latestVersion", "updateReason"}) ||
      !fields(o, QJsonValue::Bool,
              {"enabled", "compatible", "installable", "configurable",
               "updateAvailable", "updateCompatible"}) ||
      !id(o["id"].toString()) || o["id"].toString().startsWith("core.") ||
      o["id"].toString() == "core" || !fingerprint(o["sha256"].toString()) ||
      !o["settings"].isArray() || !o["config"].isObject())
    return false;
  if (o.contains("review")) {
    const auto review = o["review"].toObject();
    if (!fingerprint(review["pin"].toString()) || review["contract"].toString().isEmpty())
      return false;
  }
  if (!strings(o["platforms"]) ||
      (!strings(o["dependencies"]) && !o["dependencies"].isObject()) ||
      (o.contains("optionalDependencies") && !o["optionalDependencies"].isObject()))
    return false;
  for (const auto v : o["settings"].toArray()) {
    const auto s = v.toObject();
    if (!fields(s, QJsonValue::String, {"key", "label", "help", "kind"}) ||
        !s.contains("default") || !strings(s["choices"]))
      return false;
    for (auto key : {"min", "max"}) {
      const auto n = s.value(QLatin1String(key));
      if (!n.isUndefined() && !n.isNull() && !integer(n))
        return false;
    }
  }
  return true;
}
// A page is an edit snapshot for exactly one verified installation or package
// provider. Reject incomplete or mixed replies before publishing any new rows.
inline bool settingsPage(const QJsonObject &page) {
  static const QRegularExpression keyPattern(QStringLiteral(R"(\A[a-z][a-z0-9_-]{0,63}\z)"));
  const auto config = page["config"].toObject();
  const auto specs = page["settings"].toArray();
  if (!fingerprint(page["revision"].toString()) || !page["invalid"].isBool() ||
      !strings(page["overridden"]) || specs.isEmpty() || specs.size() > 32 ||
      config.size() != specs.size())
    return false;
  QSet<QString> keys;
  for (const auto v : specs) {
    const auto spec = v.toObject();
    const auto key = spec["key"].toString(), kind = spec["kind"].toString();
    if (!keyPattern.match(key).hasMatch() || keys.contains(key) ||
        !fields(spec, QJsonValue::String, {"label", "help"}) ||
        !strings(spec["choices"]))
      return false;
    keys.insert(key);
    const auto choices = spec["choices"].toArray();
    if (kind != "choice" && !choices.isEmpty()) return false;
    if (kind != "integer" && ((!spec["min"].isUndefined() && !spec["min"].isNull()) ||
                              (!spec["max"].isUndefined() && !spec["max"].isNull())))
      return false;
    if (kind == "choice") {
      if (choices.isEmpty() || choices.size() > 32) return false;
      QSet<QString> seen;
      for (const auto v : choices) {
        const auto text = v.toString();
        if (text.trimmed().isEmpty() || seen.contains(text)) return false;
        seen.insert(text);
      }
    }
    for (auto value : {spec.value("default"), config.value(key)}) {
      if (kind == "integer") {
        if (!integer(value) || !integer(spec["min"]) || !integer(spec["max"]) ||
            spec["min"].toDouble() < -2147483648.0 || spec["max"].toDouble() > 2147483647.0 ||
            value.toDouble() < spec["min"].toDouble() || value.toDouble() > spec["max"].toDouble())
          return false;
      } else if (kind == "boolean") {
        if (!value.isBool()) return false;
      } else if (kind == "choice") {
        if (!value.isString() || !choices.contains(value))
          return false;
      } else return false;
    }
  }
  for (const auto v : page["overridden"].toArray())
    if (page["invalid"].toBool() || !keys.remove(v.toString())) return false;
  // A renderer must be able to round-trip explicit default pins without
  // silently dropping overrides it never saw.
  for (const auto v : specs) {
    const auto spec = v.toObject();
    const auto key = spec["key"].toString();
    if (keys.contains(key) && config[key] != spec["default"]) return false;
  }
  return true;
}
// Validate a full set of proposed overrides against an edit snapshot before
// displaying a review. A successful review still requires the companion's
// owner and revision check under the settings writer lock.
inline QJsonObject proposedConfig(QJsonObject page, const QJsonObject &overrides) {
  if (!settingsPage(page) || overrides.size() > 32) return {};
  QJsonObject next;
  for (const auto item : page["settings"].toArray()) {
    const auto spec = item.toObject();
    const auto key = spec["key"].toString();
    next.insert(key, overrides.contains(key) ? overrides[key] : spec["default"]);
  }
  page["config"] = next;
  page["overridden"] = QJsonArray::fromStringList(overrides.keys());
  page["invalid"] = false;
  return settingsPage(page) ? next : QJsonObject{};
}
inline bool state(const QJsonObject &s) {
  if (!fields(s, QJsonValue::Array,
              {"installed", "available", "repositories", "providers"}))
    return false;
  QSet<QString> repos, installed, providers;
  QMap<QString, QJsonObject> owners;
  for (const auto v : s["repositories"].toArray()) {
    const auto row = v.toObject();
    const auto address = row["address"].toString();
    if (!repository(row) || repos.contains(address))
      return false;
    repos.insert(address);
  }
  // Two repositories can advertise the same uninstalled id. Install's key
  // is (repository, id); an installed id, however, has exactly one owner.
  QSet<QPair<QString, QString>> available;
  for (auto key : {QStringLiteral("installed"), QStringLiteral("available")}) {
    for (const auto v : s[key].toArray()) {
      const auto row = v.toObject();
      const auto name = row["id"].toString(), repo = row["repo"].toString();
      const bool local = key == "installed" && repo == "local:sandbox" &&
          row["contract"].toString() == "sandbox/video-filter/1" && name.startsWith("local.video-filter.");
      if (!plugin(row) || (!local && !repos.contains(repo)) || installed.contains(name))
        return false;
      // An equality token only exists for an admitted package and valid saved
      // config. Absent never means “match this id regardless of revision”.
      const auto revision = row.value("revision");
      const bool verified =
          key == "installed" && row["packageStatus"].toString() == (local ? "local" : "verified");
      if (!revision.isUndefined() &&
          (!verified || !fingerprint(revision.toString())))
        return false;
      if (verified && row["compatible"].toBool() && revision.isUndefined())
        return false;
      if (verified && row["configurable"].toBool())
        owners.insert(name, row);
      if (key == "installed")
        installed.insert(name);
      else {
        if (available.contains({repo, name}) || row["enabled"].toBool())
          return false;
        available.insert({repo, name});
      }
    }
  }
  for (const auto v : s["providers"].toArray()) {
    const auto row = v.toObject();
    const auto name = row["id"].toString();
    if (!fields(row, QJsonValue::String, {"id", "name", "contract"}) ||
        (row.contains("version") && !row["version"].isString()) ||
        !id(name) || !name.startsWith("core.") || providers.contains(name))
      return false;
    providers.insert(name);
    owners.insert(name, row);
  }
  // Things several plugins want to control and only one can. Each ID has to be
  // a provider that this snapshot also describes.
  QSet<QString> claims;
  if (s.contains("choices") && !s["choices"].isArray()) return false;
  const auto known = [&](const QJsonValue &ids) {
    if (!strings(ids)) return false;
    for (const auto v : ids.toArray()) if (!providers.contains(v.toString())) return false;
    return true;
  };
  for (const auto v : s["choices"].toArray()) {
    const auto row = v.toObject();
    const auto claim = row["claim"].toString();
    if (!fields(row, QJsonValue::String, {"claim", "title"}) || claim.isEmpty() || claims.contains(claim) ||
        !row["needed"].isBool() || !known(row["active"]) || row["options"].toArray().isEmpty())
      return false;
    claims.insert(claim);
    QSet<QString> options;
    for (const auto o : row["options"].toArray()) {
      const auto name = o.toObject()["id"].toString();
      if (!providers.contains(name) || options.contains(name) || !known(o.toObject()["runs"])) return false;
      options.insert(name);
    }
  }
  if (!s.contains("settings")) return true; // legacy backend
  const auto catalog = s["settings"].toObject();
  if (catalog["contract"].toString() != "plugin-settings/1" || !catalog["pages"].isArray())
    return false;
  for (const auto v : catalog["pages"].toArray()) {
    const auto page = v.toObject();
    const auto name = page["id"].toString();
    const auto owner = owners.take(name);
    if (owner.isEmpty() || owner["contract"] != page["contract"] ||
        owner["name"] != page["name"] || !settingsPage(page))
      return false;
    if (installed.contains(name) && (owner["settings"] != page["settings"] ||
                                      owner["config"] != page["config"]))
      return false;
  }
  for (auto i = owners.cbegin(); i != owners.cend(); ++i)
    if (installed.contains(i.key())) return false;
  return true;
}
} // namespace PluginWire

class LauncherPlugins : public QObject {
  Q_OBJECT
  Q_PROPERTY(bool localFiltersAllowed READ localFiltersAllowed CONSTANT)
  Q_PROPERTY(QVariantList installed READ installed NOTIFY changed)
  Q_PROPERTY(QVariantList available READ available NOTIFY changed)
  Q_PROPERTY(QVariantList repositories READ repositories NOTIFY changed)
  Q_PROPERTY(QVariantList providers READ providers NOTIFY changed)
  Q_PROPERTY(QVariantList settingsPages READ settingsPages NOTIFY changed)
  Q_PROPERTY(QVariantList choices READ choices NOTIFY changed)
  Q_PROPERTY(QVariantMap preview READ preview NOTIFY changed)
  Q_PROPERTY(bool busy READ busy NOTIFY changed)
  Q_PROPERTY(bool loaded READ loaded NOTIFY changed)
  Q_PROPERTY(bool ok READ ok NOTIFY changed)
  Q_PROPERTY(QString action READ action NOTIFY changed)
  Q_PROPERTY(QString target READ target NOTIFY changed)
  Q_PROPERTY(QString phase READ phase NOTIFY changed)
  Q_PROPERTY(QString message READ message NOTIFY changed)
  Q_PROPERTY(QString code READ code NOTIFY changed)
  Q_PROPERTY(int percent READ percent NOTIFY changed)

  const QString program;
  QStringList helperArgs;
  const int deadlineMs;
  QProcess *worker = nullptr;
  QTimer deadline;
  QByteArray pending;
  qsizetype received = 0;
  static constexpr qsizetype MaxLine = 4 * 1024 * 1024,
                             MaxOutput = 5 * 1024 * 1024;
  QJsonObject terminal;
  QString action_, target_, phase_, message_, code_, abortCode;
  int percent_ = -1, events = 0;
  bool needsReload = false;
  bool loaded_ = false, ok_ = false;
  QVariantList installed_, available_, repositories_, providers_, settingsPages_, choices_;
  QVariantMap preview_;

  void stop(const QString &why) {
    if (!worker || !abortCode.isEmpty())
      return;
    abortCode = why;
    pending.clear();
    terminal = {};
    if (worker->state() != QProcess::NotRunning)
      worker->kill();
    // Do not clear busy until the child is gone. A pending finished() must
    // never be mistaken for the next request, even under rapid cancel/retry.
  }
  bool parseFrame(const QByteArray &line) {
    if (!terminal.isEmpty())
      return false;
    const auto doc = QJsonDocument::fromJson(line);
    if (!doc.isObject())
      return false;
    const auto o = doc.object();
    if (o.contains("phase")) {
      static const QSet<QString> phases = {
          "downloading", "verifying", "installing", "synchronizing", "saving"};
      const auto phase = o["phase"].toString();
      const auto value = o.value("percent");
      const int n = value.toInt(-1);
      if (++events > 32 || !phases.contains(phase) || o.contains("ok") ||
          o.contains("state") || o.contains("preview") ||
          (!value.isUndefined() && (!value.isDouble() || n < 0 || n > 100)))
        return false;
      if (phase != phase_ || n != percent_) {
        phase_ = phase;
        percent_ = n;
        emit changed();
      }
      return true;
    }
    if (!o["ok"].isBool() ||
        !PluginWire::fields(o, QJsonValue::String, {"code", "message"}) ||
        o["code"].toString().isEmpty() ||
        (o["code"].toString() == "ok") != o["ok"].toBool())
      return false;
    if (o["ok"].toBool()) {
      if (action_ == "preview") {
        if (o.contains("state") ||
            !PluginWire::repository(o["preview"].toObject()))
          return false;
      } else if (o.contains("preview") ||
                 !PluginWire::state(o["state"].toObject()))
        return false;
    } else if (o.contains("preview") || o.contains("state"))
      return false;
    terminal = o; // Publish only after a clean process exit and EOF.
    return true;
  }
  void receive(QProcess *p) {
    if (p != worker)
      return;
    const auto chunk = p->readAllStandardOutput();
    if (!abortCode.isEmpty())
      return;
    received += chunk.size();
    if (received > MaxOutput) {
      stop("invalid_response");
      return;
    }
    qsizetype search = pending.size(), start = 0, end;
    pending.append(chunk);
    while ((end = pending.indexOf('\n', search)) >= 0) {
      if (end - start + 1 > MaxLine ||
          !parseFrame(pending.mid(start, end - start))) {
        stop("invalid_response");
        return;
      }
      if (!abortCode.isEmpty())
        return; // a progress listener may cancel
      search = start = end + 1;
    }
    pending.remove(0, start);
    if (pending.size() >= MaxLine)
      stop("invalid_response");
  }
  void finish(QProcess *p, bool normal, int exitCode) {
    if (worker != p)
      return;
    if (p->isOpen())
      receive(p);
    deadline.stop();
    ok_ = false;
    if (!abortCode.isEmpty())
      code_ = abortCode;
    else if (!normal || exitCode != 0)
      code_ = "backend_unavailable";
    else if (!pending.isEmpty() || terminal.isEmpty())
      code_ = "invalid_response";
    if (!code_.isEmpty()) {
      // The atomic save may precede loss of its reply. Never immediately retry
      // a write against an indeterminate local snapshot.
      if (action_ != "state" && action_ != "preview")
        needsReload = true;
      if (code_ == "cancelled")
        message_ = tr("Plugin request cancelled.");
      else if (code_ == "timeout")
        message_ = tr(
            "The plugin request timed out. Reload to check your collection.");
      else if (code_ == "backend_unavailable")
        message_ = tr("Could not run the companion plugin manager.");
      else
        message_ = tr("The companion returned an invalid plugin response. "
                      "Reload to check your collection.");
    } else {
      code_ = terminal["code"].toString();
      message_ = terminal["message"].toString();
      ok_ = terminal["ok"].toBool();
      if (ok_ && action_ == "preview")
        preview_ = terminal["preview"].toObject().toVariantMap();
      else if (ok_) {
        const auto state = terminal["state"].toObject();
        installed_ = state["installed"].toArray().toVariantList();
        available_ = state["available"].toArray().toVariantList();
        repositories_ = state["repositories"].toArray().toVariantList();
        providers_ = state["providers"].toArray().toVariantList();
        settingsPages_ = state["settings"].toObject()["pages"].toArray().toVariantList();
        choices_ = state["choices"].toArray().toVariantList();
        loaded_ = true;
        needsReload = false;
      }
    }
    terminal = {};
    pending.clear();
    phase_.clear();
    percent_ = -1;
    worker = nullptr;
    p->deleteLater();
    emit changed();
  }
  bool arguments(const QString &action, const QVariantList &args,
                 QStringList &result) const {
    if (action == "install-native") {
      if (args.size() != 1 || !localFiltersAllowed()) return false;
      // Only a name from the private inbox may come from the scene. Never
      // pass paths supplied by a repository or a plugin to the backend.
      const auto inbox = localFilters();
      const auto name = args.first().toString();
      if (!inbox.value("names").toStringList().contains(name)) return false;
      const auto stem = inbox.value("path").toString() + "/" + name;
      const auto suffix = inbox.value("workers").toStringList().contains(name) ? ".worker" : ".so";
      result << stem + ".json" << stem + suffix;
      return true;
    }
    static const QMap<QString, int> arity = {
        {"install-release", 4},
        {"state", 0},       {"preview", 1},   {"trust", 2},    {"refresh", 1},
        {"remove-repo", 1}, {"install", 2},   {"update", 1},   {"enable", 1},
        {"disable", 1},     {"configure", 2}, {"uninstall", 1},
        {"save-settings", 3}, {"choose", 2}, {"channel", 3}};
    // Check the helper options too. QProcess cannot pass embedded NULs.
    for (const auto &s : std::as_const(result))
      if (s.isEmpty() || s.contains(QChar::Null))
        return false;
    const bool releasePreview = action == "preview" && args.size() == 2;
    const bool reviewed = (action == "install" || action == "update") &&
                          args.size() == arity.value(action) + 1;
    if (reviewed && !PluginWire::fingerprint(args.last().toString())) return false;
    if (!reviewed && !releasePreview && arity.value(action, -1) != args.size())
      return false;
    if ((releasePreview || action == "install-release") &&
        !QStringList{"stable", "prerelease", "zip", "zip-prerelease"}.contains(args.value(1).toString()))
      return false;
    if (action == "install-release" && (!PluginWire::fingerprint(args.value(2).toString()) ||
        !PluginWire::id(args.value(3).toString())))
      return false;
    for (int i = 0; i < args.size(); ++i) {
      const auto &v = args[i];
      const bool config = (action == "configure" && i == 1) ||
                          (action == "save-settings" && i == 2);
      QString s;
      if (config && v.metaType().id() == QMetaType::QVariantMap)
        s = QString::fromUtf8(
            QJsonDocument::fromVariant(v).toJson(QJsonDocument::Compact));
      else if (v.metaType().id() == QMetaType::QString)
        s = v.toString();
      else
        return false;
      if (s.isEmpty() || s.contains(QChar::Null) ||
          s.toUtf8().size() > (config ? 16384 : 2048))
        return false;
      if (action == "save-settings" &&
          ((i == 0 && !PluginWire::id(s)) || (i == 1 && !PluginWire::fingerprint(s))))
        return false;
      if (config && !QJsonDocument::fromJson(s.toUtf8()).isObject())
        return false;
      if (action == "channel" && ((i == 0 && !PluginWire::id(s)) ||
          (i == 2 && s != "stable" && s != "pre-release")))
        return false;
      if (action == "choose" && i == 1 && !PluginWire::id(s))
        return false;
      if (i == 0 && (action == "install-release" || action == "preview") &&
          (args.value(1).toString() == "zip" || args.value(1).toString() == "zip-prerelease")) {
        const QUrl file(s);
        if (!file.isLocalFile() || !file.authority().isEmpty() || file.hasQuery() || file.hasFragment())
          return false;
        s = file.toLocalFile();
        if (s.contains(QChar::Null) || !QDir::isAbsolutePath(s) || s.startsWith("//") ||
            !s.endsWith(".zip", Qt::CaseInsensitive))
          return false;
      }
      result << s;
    }
    return true;
  }

public:
  bool localFiltersAllowed() const {
    return localFilterWorkersReady;
  }
  Q_INVOKABLE QVariantMap localFilters() const {
    if (!localFiltersAllowed()) return {};
    const auto package = StreamingQt::portablePackage(QFileInfo(program).absolutePath());
    const auto data = QStandardPaths::writableLocation(QStandardPaths::GenericDataLocation);
    if (data.isEmpty()) return {};
    const bool portable = QFile::exists(package + "/portable.dat");
    if (!portable && !QDir().mkpath(data)) return {};
    static const QRegularExpression validId(R"(\A[A-Za-z0-9][A-Za-z0-9._-]{0,63}\z)");
    if (storageId.endsWith('.') || !validId.match(storageId).hasMatch()) return {};
    const auto base = portable ? package + "/data" : data + "/" + storageId;
    const auto dir = base + "/plugins/inbox";
    // A fresh profile has no plugin directories until the first install.
    for (const auto &path : {base, base + "/plugins", dir}) {
      if (QFileInfo(path).isSymLink() || QFileInfo(path).isJunction() || (!QDir(path).exists() &&
          !QDir().mkdir(path, QFile::ReadOwner | QFile::WriteOwner | QFile::ExeOwner)))
        return {};
    }
    QStringList names, workers;
    static const QRegularExpression stem("^([A-Za-z0-9][A-Za-z0-9._-]{0,63})\\.(?:so|worker)\\z");
    for (const auto &file : QDir(dir).entryList({"*.so", "*.worker"}, QDir::Files | QDir::NoSymLinks, QDir::Name)) {
      const auto match = stem.match(file);
      if (!match.hasMatch()) continue;
      const auto name = match.captured(1);
      const QFileInfo binding(dir + "/" + name + ".json");
      if (!binding.isFile() || binding.isSymLink() || binding.isJunction()) continue;
      const bool workerFile = file.endsWith(".worker");
#if defined(Q_OS_WIN) || defined(Q_OS_MACOS)
      if (!workerFile) continue;
#endif
      if (QFileInfo::exists(dir + "/" + name + (workerFile ? ".so" : ".worker"))) continue;
      names.append(name);
      if (workerFile) workers.append(name);
    }
    return {{"path", dir}, {"names", names}, {"workers", workers}};
  }
  explicit LauncherPlugins(QString executable, int timeoutMs = 60000, QString appId = "streaming-client")
      : program(std::move(executable)), deadlineMs(timeoutMs), storageId(std::move(appId)) {
    deadline.setSingleShot(true);
    connect(&deadline, &QTimer::timeout, this, [this] { stop("timeout"); });
  }
  // For streaming-client-plugin-manager. Leave either directory empty to use
  // the SDK's desktop default. A full companion needs only the constructor above.
  struct Standalone {
    QString appId, appVersion;
    QString privateData = {}, bundledPlugins = {};
  };
  LauncherPlugins(QString helper, const Standalone &app, int timeoutMs = 60000)
      : LauncherPlugins(std::move(helper), timeoutMs, app.appId) {
    helperArgs = {"--app-id", app.appId, "--app-version", app.appVersion};
    if (!app.privateData.isEmpty())
      helperArgs << "--private-data" << app.privateData;
    if (!app.bundledPlugins.isEmpty())
      helperArgs << "--bundled-plugins" << app.bundledPlugins;
  }
private:
  const QString storageId;
public:
  ~LauncherPlugins() override {
    detail::ClosingProcesses closing;
    closing.stop(worker);
  }
  QVariantList installed() const { return installed_; }
  QVariantList available() const { return available_; }
  QVariantList repositories() const { return repositories_; }
  QVariantList providers() const { return providers_; }
  QVariantList settingsPages() const { return settingsPages_; }
  QVariantList choices() const { return choices_; }
  Q_INVOKABLE void showSettings(const QString &owner = {}) {
    emit settingsRequested(owner);
  }
  QVariantMap preview() const { return preview_; }
  bool busy() const { return worker != nullptr; }
  bool loaded() const { return loaded_; }
  bool ok() const { return ok_; }
  QString action() const { return action_; }
  QString target() const { return target_; }
  QString phase() const { return phase_; }
  QString message() const { return message_; }
  QString code() const { return code_; }
  int percent() const { return percent_; }
  Q_INVOKABLE void cancel() {
    if (action_ == "preview" || action_ == "state")
      stop("cancelled");
  }
  Q_INVOKABLE void run(QString action, QVariantList args = {}) {
    if (busy())
      return;
    action_ = action;
    target_ = args.value(action == "install" ? 1 : 0).toString();
    preview_.clear();
    phase_.clear();
    message_.clear();
    code_.clear();
    abortCode.clear();
    terminal = {};
    pending.clear();
    received = 0;
    events = 0;
    percent_ = -1;
    ok_ = false;
    QStringList argv = helperArgs;
    argv << "plugins" << "manage" << action;
    if (!arguments(action, args, argv)) {
      code_ = "invalid_arguments";
      message_ = tr("Invalid plugin request.");
      emit changed();
      return;
    }
    if (needsReload && action != "state" && action != "preview") {
      code_ = "reload_required";
      message_ = tr("Reload the plugin list before making more changes.");
      emit changed();
      return;
    }
    auto *p = worker = new QProcess(this);
    // Diagnostics can include paths; never mix stderr with the UI protocol.
    p->setStandardErrorFile(QProcess::nullDevice());
    connect(p, &QProcess::readyReadStandardOutput, this,
            [this, p] { receive(p); });
    connect(p, &QProcess::finished, this,
            [this, p](int n, QProcess::ExitStatus status) {
              finish(p, status == QProcess::NormalExit, n);
            });
    connect(p, &QProcess::errorOccurred, this,
            [this, p](QProcess::ProcessError e) {
              if (e == QProcess::FailedToStart)
                finish(p, false, -1);
            });
    connect(p, &QProcess::started, this, [this, p] {
      if (p == worker && !abortCode.isEmpty())
        p->kill();
    });
    deadline.start(deadlineMs);
    p->start(program, argv, QIODevice::ReadOnly);
    if (worker == p)
      emit changed();
  }
  QStringList streamArgs() const {
    return {QStringLiteral("--managed-plugins")};
  }
signals:
  void settingsRequested(const QString &owner);
  void changed();
};

} // namespace StreamingQt
