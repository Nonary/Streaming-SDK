#pragma once
#include "endpoint.h"
#include <QProcess>
#include <QJsonDocument>
#include <QJsonObject>
#include <QJsonArray>
#include <QRegularExpression>
#include <QHostAddress>
#include <QNetworkDatagram>
#include <QNetworkInterface>
#include <QPointer>
#include <QRandomGenerator>
#include <QSet>
#include <QTimer>
#include <QUdpSocket>
#include <memory>
#include <qmdnsengine/browser.h>
#include <qmdnsengine/cache.h>
#include <qmdnsengine/dns.h>
#include <qmdnsengine/message.h>
#include <qmdnsengine/query.h>
#include <qmdnsengine/resolver.h>
#include <qmdnsengine/server.h>
#include <qmdnsengine/service.h>
#include <utility>

namespace StreamingQt {
// Keep the normal multicast browser, but also issue a legacy unicast-response
// browse (RFC 6762 section 6.7). This does not require sharing UDP 5353 with
// the OS responder, and receives the bundled PTR/SRV/A reply on our own port.
class DiscoveryServer : public QMdnsEngine::Server {
public:
  DiscoveryServer(QObject *parent, const QByteArray &type) : QMdnsEngine::Server(parent), service(type) {
    if (!socket.bind(QHostAddress::AnyIPv4, 0))
      return;
    connect(&socket, &QUdpSocket::readyRead, this, [this] {
      while (socket.hasPendingDatagrams()) {
        auto packet = socket.receiveDatagram(9001);
        if (packet.senderPort() != 5353 || packet.data().size() > 9000)
          continue;
        QMdnsEngine::Message reply;
        if (QMdnsEngine::fromPacket(packet.data(), reply) &&
            reply.isResponse() && reply.transactionId() == id)
          emit messageReceived(reply);
      }
    });
  }
  void query() {
    if (socket.state() != QAbstractSocket::BoundState)
      return;
    QMdnsEngine::Query ptr;
    ptr.setName(service);
    ptr.setType(QMdnsEngine::PTR);
    QMdnsEngine::Message request;
    request.setTransactionId(id);
    request.addQuery(ptr);
    QByteArray packet;
    QMdnsEngine::toPacket(request, packet);
    for (const auto &iface : QNetworkInterface::allInterfaces()) {
      auto flags = iface.flags();
      if (!flags.testFlag(QNetworkInterface::IsUp) ||
          !flags.testFlag(QNetworkInterface::CanMulticast))
        continue;
      for (const auto &entry : iface.addressEntries()) {
        if (entry.ip().protocol() == QAbstractSocket::IPv4Protocol) {
          socket.setMulticastInterface(iface);
          socket.writeDatagram(
              packet, QHostAddress(QStringLiteral("224.0.0.251")), 5353);
          break;
        }
      }
    }
  }

private:
  const QByteArray service;
  QUdpSocket socket;
  const quint16 id = quint16(QRandomGenerator::global()->bounded(1, 65536));
};

// One bounded browse. A result is only an address suggestion, never a trust
// decision.
class Discovery : public QObject {
  Q_OBJECT
  QPointer<QObject> scope;
  const QString executable;

public:
  explicit Discovery(QString backend) : executable(std::move(backend)) {}
  Q_INVOKABLE void stop() {
    if (scope) {
      scope->deleteLater();
      scope.clear();
      emit finished();
    }
  }
  Q_INVOKABLE void scan() {
    if (scope)
      return;
    auto session = new QObject(this);
    scope = session;
    auto process = new QProcess(session);
    process->setStandardErrorFile(QProcess::nullDevice());
    connect(process, &QProcess::errorOccurred, session, [this, session](auto error) {
      if (scope == session && error == QProcess::FailedToStart) stop();
    });
    connect(process, &QProcess::readyReadStandardOutput, session, [this, session, process] {
      if (scope == session && process->bytesAvailable() > 65536) stop();
    });
    connect(process, &QProcess::finished, session,
            [this, session, process](int code, QProcess::ExitStatus status) {
      if (scope != session) return;
      const auto bytes = process->readAllStandardOutput();
      if (code || status != QProcess::NormalExit || bytes.size() > 65536) return stop();
      const auto reply = QJsonDocument::fromJson(bytes).object();
      if (reply.contains("service")) {
        const auto service = reply["service"].toString();
        static const QRegularExpression valid(R"(\A_[a-zA-Z0-9-]{1,63}\._(tcp|udp)\.local\.\z)");
        if (!valid.match(service).hasMatch()) return stop();
        browse(session, service.toLatin1());
        return;
      }
      QSet<QString> found;
      for (const auto &value : reply["hosts"].toArray()) {
        const auto host = value.toObject();
        const auto address = host["address"].toString();
        const auto name = host["name"].toString();
        if (scope != session || found.size() >= 64) break;
        if (address.isEmpty() || address.size() > 512 || found.contains(address) ||
            !providerAddress(address)) continue;
        found.insert(address);
        emit candidate(address, name.left(100));
      }
      if (scope == session) stop();
    });
    process->start(executable, {"discover"});
    QTimer::singleShot(5000, session, [this, session, process] {
      if (scope == session && process->state() != QProcess::NotRunning) stop();
    });
  }
private:
  void browse(QObject *session, const QByteArray &service) {
    auto server = new DiscoveryServer(session, service);
    auto cache = new QMdnsEngine::Cache(session);
    auto browser = new QMdnsEngine::Browser(server, service, cache, session);
    connect(
        browser, &QMdnsEngine::Browser::serviceAdded, session,
        [this, session, server, cache, pending = QSet<QString>{},
         found = std::make_shared<QSet<QString>>()](
            const QMdnsEngine::Service &s) mutable {
          auto key = QString::fromLatin1(s.hostname()) + ':' +
                     QString::number(s.port());
          if (scope != session || !s.port() || s.hostname().isEmpty() ||
              pending.size() >= 64 || pending.contains(key))
            return;
          pending.insert(key);
          auto resolver =
              new QMdnsEngine::Resolver(server, s.hostname(), cache, session);
          connect(resolver, &QMdnsEngine::Resolver::resolved, session,
                  [this, session, found,
                   name = QString::fromUtf8(s.name()).left(100),
                   port = s.port()](const QHostAddress &address) {
                    if (scope != session ||
                        address.protocol() != QAbstractSocket::IPv4Protocol ||
                        address.isMulticast() || address.isLoopback() ||
                        !address.toIPv4Address() ||
                        address == QHostAddress::Broadcast)
                      return;
                    QString endpoint =
                        address.toString() + ':' + QString::number(port);
                    if (found->size() < 64 && !found->contains(endpoint)) {
                      found->insert(endpoint);
                      emit candidate(endpoint, name);
                    }
                  });
        });
    server->query();
    QTimer::singleShot(1000, server, [server] { server->query(); });
    QTimer::singleShot(5000, session, [this, session] {
      if (scope == session)
        stop();
    });
  }
signals:
  void candidate(QString endpoint, QString name);
  void finished();
};

} // namespace StreamingQt
