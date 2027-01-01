#pragma once
#include "streamsettings.h"
#include "viewercontrols.h"
#include <QElapsedTimer>
#include <QCoreApplication>
#include <QTimer>
#include "permissionsettings.h"
#include <QCryptographicHash>
#include <QJsonArray>
#include <QProcess>
#include <QPointer>
#include <QRegularExpression>
#include <QUuid>
#include <functional>
#include <cmath>

namespace StreamingQt {

// The launcher owns this capability. No invokable, QML signal or command
// argument can supply approval, a stream address or a remote application.
struct ViewerHost {
  using Decision = std::function<void(bool)>;
  std::function<void(const QString &, Decision)> ask;
  std::function<void()> dismiss;
  std::function<bool(const QString &, const QString &, const QJsonObject &)> save;
  bool rememberAccess = false;
  // Optional native controls. Never implement these callbacks in a
  // replaceable scene. A selection alone cannot authorize a change.
  using Selection = std::function<void(int, int)>;
  std::function<void(QList<ViewerControl>, Selection)> choose = {};
  std::function<QString(const QString &, const QString &)> timing = {};
  std::function<QJsonObject(const QString &, const QString &)> video = {};
  // Resolve an automatic per-game choice after applying the final mode and
  // codec. Return zero to leave the transport default in effect.
  std::function<int(const QString &, const QString &, const QStringList &)> automaticRate = {};
};

struct ViewerFollowup {
  QString endpoint, identity, app, run;
  QStringList resume;
  QJsonObject patch;
  QElapsedTimer clock;
  bool live() const { return clock.isValid() && !clock.hasExpired(30000); }
};

class ViewerSession {
  QByteArray nonce, ticket;
  QString reviewedTiming;
  QJsonObject reviewedVideo;
  QJsonObject proposal;
  ViewerFollowup target;
  QElapsedTimer clock;
  bool ready = false, live = false, approved = false, controls = false, choosing = false;

  static QString tr(const char *text) { return QCoreApplication::translate("ViewerSession", text); }
  static bool hookIdentity(const QString &id, const QJsonValue &digest) {
    static const QRegularExpression hook(R"(\Acore\.session-hooks(?:\.[A-Za-z0-9_-]+)*\z)");
    static const QRegularExpression image(R"(\A[0-9a-f]{64}\z)");
    return id.size() <= 160 && hook.match(id).hasMatch() &&
           (digest.isNull() || image.match(digest.toString()).hasMatch());
  }
  static QString source(const QString &id, const QString &digest) {
    return digest.isEmpty() ? tr("%1 (trusted native)").arg(id)
                            : tr("%1 (image %2)").arg(id, digest.left(16));
  }

  static QString panelKeys(const QJsonObject &body) {
    static const QRegularExpression mapper(R"(\Acore\.desktop-input(?:\.[A-Za-z0-9_-]+)+\z)");
    static const QRegularExpression image(R"(\A[0-9a-f]{64}\z)");
    const auto id = body["id"].toString(), digest = body["digest"].toString();
    const auto shortcut = body["panel_shortcut"].toString();
    const QJsonObject access{{"op","access"},{"scopes",QJsonArray{"navigation.menu"}}};
    const bool additional = body["additional_controllers"] == true;
    if (body.size() != (additional ? 6 : 5) || body["proposal"] != access || id.size() > 160 ||
        !mapper.match(id).hasMatch() || !image.match(digest).hasMatch() ||
        !QStringList{"Start+Select+L1+R1","Start+Select","Hold Select","Hold Start"}.contains(shortcut)) return {};
    auto keys = shortcut == "Start+Select+L1+R1" ? shortcut : shortcut + tr(" or Start+Select+L1+R1");
    if (additional)
      return tr("Menu shortcut for %1\nAllow controllers 2–16 to use %2 for the approved menu? "
                "These presses stay local. Hold Start+Select+L1+R1 for 1.5 seconds to disconnect.")
          .arg(source(id, digest), keys);
    return tr("Controller navigation for %1\nAllow %2 or Start+Y to open its menu on any controller? "
              "While it has focus, pause game input from all controllers and send D-pad, stick, A and B actions as menu keys. "
              "Hold Start+Select+L1+R1 for 1.5 seconds to disconnect.").arg(source(id, digest), keys);
  }

  void hello(QProcess &child) {
    if (!ready || !live || !nonce.isEmpty() || child.state() != QProcess::Running) return;
    nonce = QUuid::createUuid().toString(QUuid::Id128).toLatin1();
    child.write("viewer hello " + nonce + '\n');
    if (controls) child.write("viewer controls " + nonce + '\n');
  }

  bool respond(QProcess &child, const QByteArray &command) {
    if (!live || child.state() != QProcess::Running || ticket.isEmpty()) return false;
    const auto line = "viewer " + ticket + ' ' + command + '\n';
    return child.write(line) == line.size();
  }

  bool valid(const QJsonObject &request) const {
    const auto op = request["op"].toString();
    static const QRegularExpression key(R"(\A[a-z][a-z0-9_-]{0,63}\z)");
    static const QRegularExpression surfaceName(R"(\A[a-z][a-z0-9_-]{0,63}\z)");
    if (op == "confirm-video-transfer") return request.size() == 1;
    if (op == "confirm-settings-transfer") {
      return request.size() == 2 && valid(QJsonObject{{"op", "access"},
          {"scopes", QJsonArray{"fields.read"}}, {"fields", request.value("fields")}});
    }
    if (op == "access") {
      const auto scopes = request["scopes"].toArray();
      const auto fields = request["fields"].toArray();
      const bool named = request.contains("surface");
      const auto surface = request["surface"].toString();
      const bool combined = request.contains("combinations");
      const auto risks = request["combinations"].toArray();
      if (request.size() != 2 + int(request.contains("fields")) + int(named) + int(combined) ||
          ((request.contains("fields") || named || combined) && !request["fields"].isArray()) ||
          (combined && (risks.isEmpty() || risks.size() > 5)) ||
          scopes.isEmpty() || scopes.size() > 16 || fields.size() > 16 ||
          (scopes.contains("visibility.change") && !scopes.contains("visibility.read")) ||
          ((scopes.contains("navigation.buttons") || scopes.contains("navigation.capture")) &&
           !scopes.contains("navigation.menu")) ||
          (scopes.contains("ui.menu.action") && !scopes.contains("ui.menu.contribute")) ||
          (scopes.contains("ui.menu.activate") && !scopes.contains("ui.menu.read")) ||
          (scopes.contains("ui.surface.action") && !scopes.contains("ui.surface.contribute")) ||
          (scopes.contains("ui.surface.activate") && !scopes.contains("ui.surface.read")) ||
          scopes.contains("fields.read") == fields.isEmpty()) return false;
      QStringList checked;
      for (const auto item : risks) {
        const auto risk = item.toString();
        const bool publishes = scopes.contains("ui.menu.contribute") || scopes.contains("ui.surface.contribute");
        const bool matches =
            (risk == "send-fields" && scopes.contains("fields.read")) ||
            (risk == "send-navigation" && scopes.contains("navigation.menu")) ||
            (risk == "send-labels" && (scopes.contains("ui.menu.read") || scopes.contains("ui.surface.read"))) ||
            (risk == "receive-labels" && publishes) ||
            (risk == "publish-fields" && publishes && scopes.contains("fields.read"));
        if (!matches || checked.contains(risk)) return false;
        checked << risk;
      }
      if (named && (surface == "menu" || !surfaceName.match(surface).hasMatch())) return false;
      QStringList seen;
      for (const auto item : scopes) {
        const auto scope = item.toString();
        if (scope.isEmpty() || seen.contains(scope)) return false;
        if (named && scope.startsWith("ui.menu.")) return false;
        if (!named && scope.startsWith("ui.surface.")) return false;
        seen << scope;
      }
      for (const auto item : fields) {
        const auto field = item.toObject();
        const auto contract = field["contract"].toString();
        const auto name = field["key"].toString();
        if (field.size() != 2 || !key.match(name).hasMatch() ||
            (contract != "video-filter/1" && contract != "video-draw/1" && contract != "video-pacing/1") ||
            seen.contains(contract + "/" + name)) return false;
        seen << contract + "/" + name;
      }
      return true;
    }
    if (op == "controller") {
      const bool sticks = request.contains("deadzone"), motors = request.contains("rumble");
      const int radius = request["deadzone"].toInt(-1), percent = request["rumble"].toInt(-1);
      return (sticks || motors) && request.size() == 1 + int(sticks) + int(motors) &&
             (!sticks || (0 <= radius && radius <= 25)) &&
             (!motors || (0 <= percent && percent <= 100));
    }
    if (op == "player") {
      const int player = request["player"].toInt(-1);
      const bool observe = request["observe"].isBool() && request["observe"].toBool();
      const bool sticks = request.contains("deadzone"), motors = request.contains("rumble");
      const int radius = request["deadzone"].toInt(-1), percent = request["rumble"].toInt(-1);
      return player >= 2 && player <= 16 && request["observe"].isBool() &&
             (observe || sticks || motors) && request.size() == 3 + int(sticks) + int(motors) &&
             (!sticks || (0 <= radius && radius <= 25)) &&
             (!motors || (0 <= percent && percent <= 100));
    }
    if (op == "activate") {
      static const QRegularExpression plain(R"(\A[\p{L}\p{N} _.+!?,()-]+\z)");
      const auto label = request["label"].toString();
      const bool named = request.contains("surface");
      static const QRegularExpression surfaceName(R"(\A[a-z][a-z0-9_-]{0,63}\z)");
      if (named && (request["surface"].toString() == "menu" ||
                    !surfaceName.match(request["surface"].toString()).hasMatch())) return false;
      return request.size() == (named ? 5 : 4) && hookIdentity(request["owner"].toString(), request["image"]) &&
             label.size() <= 96 && label.toUtf8().size() <= 96 && label.trimmed() == label &&
             plain.match(label).hasMatch();
    }
    if (op == "set") {
      static const QRegularExpression owner(R"(\Acore\.[a-z][A-Za-z0-9_.-]{0,63}\z)");
      const auto value = request["value"];
      static const QRegularExpression controls(R"([\p{Cc}\p{Cf}])");
      return request.size() == 4 && owner.match(request["owner"].toString()).hasMatch() &&
             key.match(request["key"].toString()).hasMatch() &&
             (value.isBool() || value.isDouble() ||
              (value.isString() && value.toString().toUtf8().size() <= 128 &&
               !controls.match(value.toString()).hasMatch()));
    }
    if (op == "horizon") {
      const auto approved = request["approved"].toObject();
      const double value = request["horizon_us"].toDouble(-1);
      const double min = approved["min"].toDouble(-1), max = approved["max"].toDouble(-1);
      return request.size() == 3 && approved.size() == 2 && value >= 0 && value <= 25000 &&
             min >= 0 && min <= value && value <= max && max <= 25000 &&
             std::floor(value) == value && std::floor(min) == min && std::floor(max) == max;
    }
    if (op == "disconnect") return request.size() == 1;
    if (target.resume.isEmpty()) return false;
    if (op == "end") return request.size() == 1;
    if (op != "settings" && op != "reconnect") return false;
    auto flags = target.resume.mid(1);
    return request.size() == 2 && StreamSettings::applyArgs(flags, request["patch"].toObject());
  }

  QString question(const QString &id, const QString &digest, bool shared = false) const {
    const auto op = proposal["op"].toString();
    auto text = tr("Request from %1\n").arg(source(id, digest));
    if (op == "confirm-video-transfer")
      return text + tr("This plugin can send data to the paired host %1. Allow it to read compressed video from this stream during this playback?").arg(target.endpoint);
    if (op == "confirm-settings-transfer") {
      QStringList fields;
      for (const auto field : proposal["fields"].toArray())
        fields << field.toObject()["contract"].toString() + " / " + field.toObject()["key"].toString();
      return text + tr("This plugin could send the following settings to the paired host %1.\n%2\nAllow this combination for this playback?")
          .arg(target.endpoint, fields.join(", "));
    }
    if (op == "access") {
      QStringList list;
      for (const auto value : proposal["scopes"].toArray()) {
        const auto key = value.toString();
        if (key == "visibility.read") list << tr("read graph visibility");
        else if (key == "visibility.change") list << tr("change graph visibility");
        else if (key == "stream.read") list << tr("read requested bitrate, V-Sync and VRR mode");
        else if (key == "navigation.menu")
          list << (shared
              ? tr("open its menu on any controller's Start+Y and receive D-pad, stick, A and B actions while focused")
              : tr("use player one's Start+Y to open its menu and receive D-pad, A and B actions only while its menu has focus"));
        else if (key == "navigation.buttons")
          list << tr("read player one's button presses and releases for custom shortcuts while the viewer has focus, including during gameplay");
        else if (key == "navigation.capture")
          list << tr("pause player one's controller input to the game while this menu has focus");
        else if (key == "controller.activity")
          list << tr("read player one's stick movement in 5% steps while this viewer has focus");
        else if (key == "controller.players")
          list << tr("read stick movement in 5% steps for additional players and request separate player-specific stick or motor limits");
        else if (key == "metrics.audio") list << tr("read audio buffer measurements");
        else if (key == "video.monochrome") list << tr("display incoming video in monochrome during this playback");
        else if (key == "video.samples") list << tr("read 64 x 36 snapshots of incoming video up to 20 times per second, which may show private content");
        else if (key == "video.frame.read") list << tr("read full decoded video frame pixels, which may show private content");
        else if (key == "video.frame.write") list << tr("replace decoded video frame pixels with arbitrary data");
        else if (key == "video.frame.transform") list << tr("read decoded video frame pixels and replace them with arbitrary data");
        else if (key == "video.frame.generate") list << tr("add generated video frames without reading incoming pixels");
        else if (key == "audio.samples") list << tr("read short samples of decoded game audio, which may include voices");
        else if (key == "audio.levels") list << tr("read peak and RMS measurements for each game audio channel");
        else if (key == "audio.equalizer") list << tr("adjust bass, midrange and treble, blend stereo channels or mute game audio");
        else if (key == "audio.mix") list << tr("reduce or mute game audio, adjust stereo balance and blend channels to mono");
        else if (key == "metrics.pacing") list << tr("read frame pacing measurements");
        else if (key == "ui.menu.contribute") list << tr("share a text row with approved menu plugins");
        else if (key == "ui.menu.action") list << tr("receive confirmed selections of its row");
        else if (key == "ui.menu.read") list << tr("read menu labels and contributor names");
        else if (key == "ui.menu.activate") list << tr("request confirmation for menu selections");
        else if (key == "ui.surface.contribute") list << tr("share a text row on the named “%1” surface").arg(proposal["surface"].toString());
        else if (key == "ui.surface.action") list << tr("receive confirmed selections from the named “%1” surface").arg(proposal["surface"].toString());
        else if (key == "ui.surface.read") list << tr("read labels and contributor names on the named “%1” surface").arg(proposal["surface"].toString());
        else if (key == "ui.surface.activate") list << tr("request confirmation for selections on the named “%1” surface").arg(proposal["surface"].toString());
        else if (key == "fields.read") {
          QStringList fields;
          for (const auto item : proposal["fields"].toArray()) {
            const auto field = item.toObject();
            fields << field["contract"].toString() + " / " + field["key"].toString();
          }
          if (fields.isEmpty() || fields.size() > 16) return {};
          list << tr("read plugin settings (%1)").arg(fields.join(", "));
        }
        else return {};
      }
      if (list.isEmpty() || list.size() > 16) return {};
      for (const auto item : proposal["combinations"].toArray()) {
        const auto risk = item.toString();
        if (risk == "send-fields") text += tr("This plugin could send settings to %1. Separate confirmation required.").arg(target.endpoint);
        if (risk == "send-navigation") text += tr("This plugin could send menu button presses to %1.").arg(target.endpoint);
        if (risk == "send-labels") text += tr("This plugin could send labels and contributor names to %1.").arg(target.endpoint);
        if (risk == "receive-labels") text += tr("Messages from %1 could influence the labels this plugin displays.").arg(target.endpoint);
        if (risk == "publish-fields") text += tr("This plugin could share settings with other plugins through visible labels.");
        text += '\n';
      }
      return text + tr("Allow this plugin to %1 during this playback?").arg(list.join(", "));
    }
    if (op == "controller") {
      QStringList limits;
      if (proposal.contains("deadzone"))
        limits << tr("Ignore movement within %1% of each stick's center.").arg(proposal["deadzone"].toInt());
      if (proposal.contains("rumble"))
        limits << tr("Limit future rumble and trigger vibration to %1% of their strength.").arg(proposal["rumble"].toInt());
      return text + limits.join("\n") +
          tr("\nApply these limits to player one's supported controller while this viewer has focus? "
             "They end with this plugin or playback.");
    }
    if (op == "player") {
      QStringList limits;
      if (proposal["observe"].toBool())
        limits << tr("Read player %1's stick movement in 5% steps while this viewer has focus.").arg(proposal["player"].toInt());
      if (proposal.contains("deadzone"))
        limits << tr("Ignore movement within %1% of each stick's center.").arg(proposal["deadzone"].toInt());
      if (proposal.contains("rumble"))
        limits << tr("Limit future rumble and trigger vibration to %1% of their strength.").arg(proposal["rumble"].toInt());
      return text + limits.join("\n") +
          tr("\nApply these limits only to player %1's supported controller while this viewer has focus? They end with this plugin or playback.")
              .arg(proposal["player"].toInt());
    }
    if (op == "activate") {
      const auto surface = proposal["surface"].toString();
      const auto where = surface.isEmpty() ? tr("the menu") : tr("surface “%1”").arg(surface);
      return text + tr("Send one selection from %1 to %2?\nPlugin label: “%3”")
          .arg(where, source(proposal["owner"].toString(), proposal["image"].toString()),
               proposal["label"].toString());
    }
    if (op == "set") {
      const auto value = proposal["value"];
      return text + tr("Save and apply %1 = %2 in %3? This also changes future streams.")
          .arg(proposal["key"].toString(),
               value.isBool() ? (value.toBool() ? tr("on") : tr("off")) : value.toVariant().toString(),
               proposal["owner"].toString());
    }
    if (op == "horizon")
      return text + tr("Change this playback's queue horizon to %1 µs? Approved range: %2 to %3 µs. This ends with playback.")
          .arg(proposal["horizon_us"].toDouble())
          .arg(proposal["approved"]["min"].toDouble())
          .arg(proposal["approved"]["max"].toDouble());
    if (op == "disconnect") return text + tr("Disconnect this viewer? The game will keep running.");
    text += tr("Game %1 on %2\n").arg(target.app, target.endpoint);
    if (op == "end")
      return text + tr("Disconnect and end the game on the remote PC? Unsaved progress may be lost.");
    QStringList changes;
    const auto patch = proposal.value("patch").toObject();
    auto describe = [&](const QJsonObject &fields) {
      for (auto i = fields.begin(); i != fields.end(); ++i) {
        if (i->isObject()) continue;
        changes << i.key() + " = " + (i->isBool() ? (i->toBool() ? tr("on") : tr("off"))
                                                   : i->toVariant().toString());
      }
    };
    describe(patch);
    describe(patch["video"].toObject());
    if (changes.isEmpty()) return {};
    text += changes.join(", ") + "\n";
    return text + (op == "reconnect"
        ? tr("Save these game settings and reconnect to the same game now?")
        : tr("Save these game settings? Visibility applies now. Other settings apply on the next connection."));
  }

  void clear() {
    ticket.clear();
    reviewedTiming.clear();
    reviewedVideo = {};
    proposal = {};
    approved = false;
    choosing = false;
    clock.invalidate();
  }

  QString timing(const ViewerHost &host) const {
    if (!host.timing || !host.save || target.resume.isEmpty() ||
        target.endpoint.isEmpty() || target.app.isEmpty()) return {};
    const auto profile = host.timing(target.endpoint, target.app);
    if (!StreamSettings::validVrr(profile)) return {};
    // Only change the current game's effective profile. A launch with
    // different or absent timing arguments cannot be reviewed this way.
    const auto active = profile.startsWith('1') ? profile : QStringLiteral("0");
    int found = 0;
    for (const auto &arg : target.resume) {
      if (!arg.startsWith("--vrr=")) continue;
      if (arg.mid(6) != active) return {};
      ++found;
    }
    if (found != 1) return {};
    auto changed = profile;
    changed[0] = profile.startsWith('1') ? '0' : '1';
    auto flags = target.resume.mid(1);
    return StreamSettings::applyArgs(flags, {{"vrr", changed}}) ? profile : QString{};
  }

  QJsonObject videoProfile(const ViewerHost &host) const {
    if (!host.video || !host.save || target.resume.isEmpty() ||
        target.endpoint.isEmpty() || target.app.isEmpty()) return {};
    return host.video(target.endpoint, target.app);
  }

  void showControls(const QJsonObject &body, ViewerHost &host, QProcess &child) {
    if (!controls || !host.choose || !ticket.isEmpty()) return;
    const auto number = body["ticket"].toString().toLatin1();
    if (!number.toULongLong() || QByteArray::number(number.toULongLong()) != number) return;
    ticket = number;
    const auto profile = timing(host);
    const auto video = videoProfile(host);
    const auto rows = ViewerControl::read(body, profile, video, target.resume.mid(1));
    if (rows.isEmpty()) {
      respond(child, "deny");
      clear();
      return;
    }
    choosing = true;
    clock.start();
    auto guard = QPointer<QProcess>(&child);
    auto current = [this, guard, key = nonce, number] {
      return guard && live && key == nonce && number == ticket;
    };
    QTimer::singleShot(29000, &child, [this, &host, guard, current] {
      if (!current()) return;
      respond(*guard, "deny");
      clear();
      if (host.dismiss) host.dismiss();
    });
    host.choose(rows, [this, &host, guard, current, rows, profile, video](int row, int offset) {
      if (!current() || !choosing) return;
      choosing = false;
      const auto item = rows.value(row);
      if (item.kind == ViewerControl::Controllers && item.allows(offset) && !clock.hasExpired(29000)) {
        // A private submenu, with no device operation or new authority.
        respond(*guard, "controllers");
        clear();
        return;
      }
      const auto text = item.question(offset);
      if (row < 0 || row >= rows.size() || text.isEmpty() || clock.hasExpired(29000)) {
        respond(*guard, "deny");
        clear();
        return;
      }
      host.ask(text, [this, &host, current, guard, item, offset, profile, video](bool yes) {
        if (!current() || approved) return;
        const bool allow = yes && !clock.hasExpired(29000);
        QJsonObject patch;
        if (allow && item.kind == ViewerControl::Vrr && profile == timing(host)) {
          auto changed = profile;
          changed[0] = offset ? '1' : '0';
          patch.insert("vrr", changed);
          reviewedTiming = profile;
        } else if (allow && (item.kind == ViewerControl::Vsync || item.kind == ViewerControl::Bitrate) &&
                   !video.isEmpty() && video == videoProfile(host)) {
          QJsonObject field;
          if (item.kind == ViewerControl::Vsync) field.insert("vsync", bool(offset));
          else field.insert("kbps", offset * item.rateStep);
          patch.insert("video", field);
          reviewedVideo = video;
        }
        if (!patch.isEmpty()) {
          proposal = {{"op", "reconnect"}, {"patch", patch}};
          approved = valid(proposal);
          if (approved && respond(*guard, "reconnect")) return;
        }
        respond(*guard, allow ? item.command(offset) : QByteArray("deny"));
        clear();
      });
    });
  }

public:
  void start(ViewerFollowup context) {
    *this = ViewerSession();
    target = std::move(context);
  }
  void connected(QProcess &child) {
    live = true;
    hello(child);
  }
  void stop(ViewerHost &host, QProcess &child) {
    if (live && !nonce.isEmpty() && child.state() == QProcess::Running)
      child.write("viewer revoke\n");
    live = false;
    nonce.clear();
    clear();
    if (host.dismiss) host.dismiss();
  }

  // A proposal is an authenticated notification from this child only.
  // Confirming it produces one answer. Effects require a distinct commit
  // from the still-current hook, after rechecking cancellation.
  void receive(const QByteArray &line, ViewerHost &host, QProcess &child, ViewerFollowup &next) {
    if (!host.ask || child.state() != QProcess::Running) return;
    if (line == "ui-viewer-ready") {
      ready = true;
      hello(child);
      return;
    }
    if (line == "ui-viewer-controls-ready") {
      if (host.choose && !controls) {
        controls = true;
        if (live && !nonce.isEmpty()) child.write("viewer controls " + nonce + '\n');
      }
      return;
    }
    if (!live || nonce.isEmpty()) return;
    const QByteArray ask = "ui-viewer-ask " + nonce + ' ', commit = "ui-viewer-commit " + nonce + ' ';
    const QByteArray menu = "ui-viewer-controls " + nonce + ' ';
    if (line.startsWith(menu)) {
      showControls(QJsonDocument::fromJson(line.mid(menu.size())).object(), host, child);
    } else if (line.startsWith(ask)) {
      if (!ticket.isEmpty()) return;
      const auto body = QJsonDocument::fromJson(line.mid(ask.size())).object();
      const auto number = body["ticket"].toString().toLatin1();
      const auto id = body["id"].toString(), digest = body["digest"].toString();
      if (!number.toULongLong() || QByteArray::number(number.toULongLong()) != number) return;
      ticket = number;
      proposal = body["proposal"].toObject();
      const bool shared = body.contains("shared_navigation");
      const bool keys = body.contains("panel_shortcut");
      const bool additional = body.contains("additional_controllers");
      auto text = keys ? panelKeys(body) :
          (hookIdentity(id, body["digest"]) && valid(proposal) ? question(id, digest, shared) : QString{});
      if (additional && !keys) text.clear();
      // Only the trusted viewer can offer to withhold game input. No new
      // button data is sent to the scene. An old receipt covers navigation
      // alone, so keep its answer and its saved identity separate.
      const bool protect = body.contains("protect_gamepad");
      if (shared && (!protect || body["shared_navigation"] != true)) text.clear();
      if (protect && !text.isEmpty()) {
        const auto scopes = proposal["scopes"].toArray();
        if (body["protect_gamepad"] != true || proposal["op"] != "access" ||
            !scopes.contains("navigation.menu") || scopes.contains("navigation.buttons") ||
            scopes.contains("navigation.capture")) text.clear();
        else if (shared)
          text += tr(" Menu focus pauses game input from all controllers. Start+Y goes back.");
        else text += tr(" Menu focus pauses player one's game input. Start+Y goes back.");
      }
      if (text.isEmpty()) {
        respond(child, "deny");
        clear();
        return;
      }
      // Persist access and plugin setting changes. A setting value is not a
      // permission: once the user has approved a plugin image to change one
      // setting, later values of that setting must not re-prompt. A new
      // image, owner or setting still asks, as do quit and controller
      // adjustments, which always require a fresh user decision.
      const QByteArray allow = additional ? "allow-panel-shortcut" : keys ? "allow-panel-keys" :
          (shared ? "allow-controllers" : (protect ? "allow-focus" : "allow"));
      QString permission;
      const bool rememberable = (proposal["op"] == "access" && !proposal.contains("combinations")) ||
          proposal["op"] == "set";
      if (host.rememberAccess && !digest.isEmpty() && rememberable) {
        QJsonArray identity{id, digest, target.identity, target.endpoint, target.app,
                            proposal["op"] == "set"
                                ? QJsonObject{{"op", "set"}, {"owner", proposal["owner"]},
                                              {"key", proposal["key"]}}
                                : proposal};
        if (protect) identity.append("protect_gamepad");
        if (shared) identity.append("shared_navigation");
        if (keys) identity.append(body["panel_shortcut"]);
        if (additional) identity.append("additional_controllers");
        const auto subject = QJsonDocument(identity).toJson(QJsonDocument::Compact);
        permission = "viewerPermissions/v1/" + QString::fromLatin1(
            QCryptographicHash::hash(subject, QCryptographicHash::Sha256).toHex());
        if (permissionMatches(PermissionSettings{}, permission, true)) {
          respond(child, allow);
          clear();
          return;
        }
      }
      clock.start();
      auto guard = QPointer<QProcess>(&child);
      auto current = [this, guard, key = nonce, number] {
        return guard && live && key == nonce && number == ticket;
      };
      QTimer::singleShot(29000, &child, [this, &host, guard, current] {
        if (!current()) return;
        respond(*guard, "deny");
        clear();
        if (host.dismiss) host.dismiss();
      });
      const auto prompt = permission.isEmpty() ? text :
          text + tr("\nRemember this approval for this plugin and game.");
      host.ask(prompt, [this, guard, current, permission, allow](bool yes) {
        if (!current() || approved) return;
        approved = yes && !clock.hasExpired(29000);
        const bool sent = respond(*guard, approved ? allow : QByteArray("deny"));
        if (sent && approved && !permission.isEmpty()) PermissionSettings{}.setValue(permission, true);
        if (!sent || !approved ||
            proposal["op"] == "access" || proposal["op"] == "confirm-settings-transfer" ||
            proposal["op"] == "confirm-video-transfer" || proposal["op"] == "set" ||
            proposal["op"] == "activate" || proposal["op"] == "controller" ||
            proposal["op"] == "player") clear();
      });
    } else if (approved && line == commit + ticket && !clock.hasExpired(29000)) {
      const auto op = proposal["op"].toString();
      const auto patch = proposal.value("patch").toObject();
      bool ok = valid(proposal) && (reviewedTiming.isEmpty() || reviewedTiming == timing(host)) &&
                (reviewedVideo.isEmpty() || reviewedVideo == videoProfile(host));
      if (ok && !patch.isEmpty())
        ok = host.save && host.save(target.endpoint, target.app, patch);
      const bool close = ok && op != "settings" && op != "horizon" && op != "player";
      const bool sent = respond(child, ok ? "applied" : "deny");
      clear();
      if (!sent || !close) return;
      if (op == "reconnect" || op == "end") {
        next = target;
        next.patch = patch;
        next.clock.start();
      }
      live = false;
      child.closeWriteChannel();
    }
  }
};

} // namespace StreamingQt
