// ENet stays on one worker. Rust never depends on the platform's ENet struct
// layout.
#ifdef _WIN32
#include <winsock2.h>
#include <ws2tcpip.h>
#else
#include <arpa/inet.h>
#endif
#include <enet/enet.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef struct {
  ENetHost *host;
  ENetPeer *peer;
} Link;
void ml_net_close(Link *link) {
  if (link->peer)
    enet_peer_disconnect_now(link->peer, 0);
  if (link->host)
    enet_host_destroy(link->host);
  enet_deinitialize();
  free(link);
}
Link *ml_net_open(const char *ip, uint16_t port, uint32_t token) {
  ENetAddress addr = {0};
  struct sockaddr_storage storage = {0};
  struct sockaddr_in *v4 = (struct sockaddr_in *)&storage;
  struct sockaddr_in6 *v6 = (struct sockaddr_in6 *)&storage;
  if (enet_initialize() != 0)
    return NULL;
  Link *l = calloc(1, sizeof(*l));
  if (!l) {
    enet_deinitialize();
    return NULL;
  }
  if (inet_pton(AF_INET, ip, &v4->sin_addr) == 1) {
    v4->sin_family = AF_INET;
    enet_address_set_address(&addr, (struct sockaddr *)v4, sizeof(*v4));
  } else if (inet_pton(AF_INET6, ip, &v6->sin6_addr) == 1) {
    v6->sin6_family = AF_INET6;
    enet_address_set_address(&addr, (struct sockaddr *)v6, sizeof(*v6));
  } else
    goto fail;
  enet_address_set_port(&addr, port);
  l->host = enet_host_create(storage.ss_family, NULL, 1, 48, 0, 0);
  if (!l->host)
    goto fail;
  l->peer = enet_host_connect(l->host, &addr, 48, token);
  if (l->peer)
    return l;
fail:
  ml_net_close(l);
  return NULL;
}
int ml_net_poll(Link *l, uint8_t *out, size_t cap, uint32_t *times,
                unsigned wait_ms) {
  ENetEvent e;
  int result = enet_host_service(l->host, &e, wait_ms);
  times[0] = l->peer->roundTripTime;
  times[1] = l->peer->roundTripTimeVariance;
  if (result <= 0)
    return result;
  if (e.type == ENET_EVENT_TYPE_CONNECT)
    return 1;
  if (e.type != ENET_EVENT_TYPE_RECEIVE)
    return -1;
  size_t n = e.packet->dataLength;
  if (n <= cap)
    memcpy(out, e.packet->data, n);
  enet_packet_destroy(e.packet);
  return n > cap || n < 2 ? 0 : (int)n;
}
int ml_net_send(Link *l, uint8_t channel, uint8_t mode, const uint8_t *data,
                size_t n) {
  if (channel >= l->peer->channelCount)
    return 0;
  ENetPacket *packet =
      enet_packet_create(data, n,
                         mode == 1   ? ENET_PACKET_FLAG_RELIABLE
                         : mode == 2 ? ENET_PACKET_FLAG_UNSEQUENCED
                                     : 0);
  if (!packet)
    return 0;
  if (enet_peer_send(l->peer, channel, packet) != 0) {
    enet_packet_destroy(packet);
    return 0;
  }
  return 1;
}
