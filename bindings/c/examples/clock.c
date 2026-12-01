/*
 * A MoQ client and server in one process over a toy in-memory transport: the server publishes a tick per group,
 * every second one in a datagram, the client subscribes and prints them. A real application implements moq_transport on its QUIC stack instead.
 *
 * cargo build -p moq_ffi
 * cc -Wall -Imoq_ffi/include moq_ffi/examples/clock.c target/debug/libmoq_ffi.a -lm -o target/debug/clock
 */
#include <stdio.h>
#include <string.h>

#include "moq.h"

#define MAX_STREAMS 64
#define STREAM_BUF 4096
#define MAX_DATAGRAMS 8
#define DATAGRAM_BUF 1200
#define OBJECTS 5
#define MOQ_DRAFT 19

/* One side of a stream: what this endpoint received, and the state of what it sends. */
struct stream {
    bool used;
    uint64_t id;
    uint8_t data[STREAM_BUF];
    size_t len, read;
    bool fin, fin_read, reset, reset_read;
    uint64_t reset_code;
    bool fin_sent, stopped;
    uint64_t stop_code;
};

/* A received datagram. */
struct datagram {
    uint8_t data[DATAGRAM_BUF];
    size_t len;
};

struct endpoint {
    const char *name;
    struct stream streams[MAX_STREAMS];
    struct datagram datagrams[MAX_DATAGRAMS];
    size_t datagrams_read, datagrams_received;
    struct endpoint *peer;
    uint64_t next_bidi, next_uni;
};

static struct stream *stream(struct endpoint *e, uint64_t id) {
    struct stream *unused = NULL;
    for (int i = 0; i < MAX_STREAMS; i++) {
        if (e->streams[i].used && e->streams[i].id == id) return &e->streams[i];
        if (!e->streams[i].used && !unused) unused = &e->streams[i];
    }
    if (unused) {
        memset(unused, 0, sizeof *unused);
        unused->used = true;
        unused->id = id;
    }
    return unused;
}

static size_t min(size_t a, size_t b) { return a < b ? a : b; }

static int64_t recv_stream(void *ctx, uint64_t id, uint8_t *buf, size_t len, uint64_t *code) {
    struct stream *s = stream(ctx, id);
    if (!s) return MOQ_FAILED;
    if (s->reset) {
        s->reset_read = true;
        *code = s->reset_code;
        return MOQ_STREAM_RESET;
    }
    if (s->read < s->len) {
        size_t n = min(len, s->len - s->read);
        memcpy(buf, s->data + s->read, n);
        s->read += n;
        return (int64_t)n;
    }
    if (s->fin) {
        s->fin_read = true;
        return MOQ_FIN;
    }
    return MOQ_DONE;
}

static int64_t send_stream(void *ctx, uint64_t id, const uint8_t *data, size_t len, bool fin, uint64_t *code) {
    struct endpoint *e = ctx;
    struct stream *own = stream(e, id), *peer = stream(e->peer, id);
    if (!own || !peer) return MOQ_FAILED;
    if (own->stopped) {
        *code = own->stop_code;
        return MOQ_STREAM_STOPPED;
    }
    if (own->fin_sent) return MOQ_INVALID_STREAM_STATE;
    size_t n = min(len, STREAM_BUF - peer->len);
    if (n == 0 && len > 0) return MOQ_DONE;
    memcpy(peer->data + peer->len, data, n);
    peer->len += n;
    if (fin && n == len) own->fin_sent = peer->fin = true;
    return (int64_t)n;
}

static int64_t send_stream_if_capacity(void *ctx, uint64_t id, const uint8_t *data, size_t len, bool fin,
                                       uint64_t *code) {
    struct endpoint *e = ctx;
    struct stream *peer = stream(e->peer, id);
    if (peer && len > STREAM_BUF - peer->len) return MOQ_INSUFFICIENT_CAPACITY;
    return send_stream(ctx, id, data, len, fin, code);
}

static int64_t open_stream(void *ctx, bool bidi) {
    struct endpoint *e = ctx;
    uint64_t *next = bidi ? &e->next_bidi : &e->next_uni;
    if (!stream(e, *next)) return MOQ_INSUFFICIENT_CAPACITY;
    uint64_t id = *next;
    *next += 4;
    return (int64_t)id;
}

static void set_stream_priority(void *ctx, uint64_t id, uint8_t urgency, uint8_t order, bool incremental) {
    (void)ctx, (void)id, (void)urgency, (void)order, (void)incremental;
}

static void reset_stream(void *ctx, uint64_t id, uint64_t code) {
    struct endpoint *e = ctx;
    struct stream *peer = stream(e->peer, id);
    if (peer) peer->reset = true, peer->reset_code = code;
}

static bool stop_sending(void *ctx, uint64_t id, uint64_t code) {
    struct endpoint *e = ctx;
    struct stream *own = stream(e, id), *peer = stream(e->peer, id);
    if (own) own->read = own->len, own->fin = own->fin_read = true;
    if (peer) peer->stopped = true, peer->stop_code = code;
    return true;
}

static bool stream_stopped(void *ctx, uint64_t id) {
    struct stream *s = stream(ctx, id);
    return s && s->stopped;
}

/* in memory, delivered is acknowledged */
static bool stream_finished(void *ctx, uint64_t id) {
    struct stream *s = stream(ctx, id);
    return !s || s->fin_sent;
}

static void close_session(void *ctx, uint32_t code, const uint8_t *reason, size_t len) {
    struct endpoint *e = ctx;
    printf("%s closes: %u %.*s\n", e->name, code, (int)len, (const char *)reason);
}

/* unreliable in general, here dropped only when the peer's queue is full */
static int64_t send_datagram(void *ctx, const uint8_t *data, size_t len) {
    struct endpoint *peer = ((struct endpoint *)ctx)->peer;
    if (len > DATAGRAM_BUF || peer->datagrams_received - peer->datagrams_read == MAX_DATAGRAMS) return MOQ_DONE;
    struct datagram *d = &peer->datagrams[peer->datagrams_received++ % MAX_DATAGRAMS];
    memcpy(d->data, data, len);
    d->len = len;
    return 0;
}

static int64_t recv_datagram(void *ctx, uint8_t *buf, size_t len) {
    struct endpoint *e = ctx;
    if (e->datagrams_read == e->datagrams_received) return MOQ_DONE;
    struct datagram *d = &e->datagrams[e->datagrams_read++ % MAX_DATAGRAMS];
    size_t n = min(len, d->len);
    memcpy(buf, d->data, n);
    return (int64_t)n;
}

static moq_transport transport(struct endpoint *e) {
    return (moq_transport){e, recv_stream, send_stream, send_stream_if_capacity, open_stream, set_stream_priority,
                           reset_stream, stop_sending, stream_stopped, stream_finished, close_session,
                           send_datagram, recv_datagram};
}

/* What a QUIC stack's event loop would do on news: hand the readable streams to the session. */
static void handle(moq_session *session, struct endpoint *e) {
    uint64_t readable[MAX_STREAMS];
    size_t len = 0;
    for (int i = 0; i < MAX_STREAMS; i++) {
        struct stream *s = &e->streams[i];
        if (s->used && (s->read < s->len || (s->fin && !s->fin_read) || (s->reset && !s->reset_read)))
            readable[len++] = s->id;
    }
    moq_session_handle(session, readable, len);
}

int main(void) {
    static struct endpoint client_endpoint = {.name = "client", .next_bidi = 0, .next_uni = 2};
    static struct endpoint server_endpoint = {.name = "server", .next_bidi = 1, .next_uni = 3};
    client_endpoint.peer = &server_endpoint;
    server_endpoint.peer = &client_endpoint;
    moq_transport client_transport = transport(&client_endpoint), server_transport = transport(&server_endpoint);

    moq_session *server = moq_session_accept(&server_transport, MOQ_DRAFT);
    moq_session *client = moq_session_connect(&client_transport, MOQ_DRAFT);
    if (!server || !client) return 1;

    int64_t subscription = -1, published = -1;
    uint64_t group = 0;
    int received = 0;
    for (int tick = 0; tick < 100 && received < OBJECTS; tick++) {
        handle(server, &server_endpoint);
        handle(client, &client_endpoint);

        moq_event event;
        while (moq_session_next_event(server, &event)) {
            if (event.kind == MOQ_EVENT_SUBSCRIBE_REQUEST) {
                printf("server: subscribe request for %s\n", event.track);
                published = moq_session_accept_subscribe(server, event.request_id);
            }
        }
        if (subscription < 0 && moq_session_initialized(client)) {
            subscription = moq_session_subscribe(client, "clock--tick");
        }
        while (moq_session_next_event(client, &event)) {
            if (event.kind == MOQ_EVENT_SUBSCRIBE_OK) printf("client: subscribed, track alias %llu\n",
                                                             (unsigned long long)event.track_alias);
            if (event.kind == MOQ_EVENT_REQUEST_FAILED) return 1;
        }

        if (published >= 0) {
            char payload[32];
            size_t len = (size_t)snprintf(payload, sizeof payload, "tick %llu", (unsigned long long)group);
            if (group % 2) {
                moq_session_send_datagram(server, (uint64_t)published, group, 0, (const uint8_t *)payload, len, true);
            } else {
                int64_t sent = moq_session_send_object(server, (uint64_t)published, group, 0,
                                                       (const uint8_t *)payload, len, true);
                if (sent == (int64_t)len) moq_session_finish_group(server, (uint64_t)published, group);
            }
            group++;
        }

        uint64_t aliases[8];
        size_t tracks = moq_session_readable(client, aliases, 8);
        for (size_t i = 0; i < tracks && i < 8; i++) {
            moq_object object;
            while (moq_session_recv_object(client, aliases[i], &object) == 1) {
                uint8_t payload[64];
                int64_t len = moq_session_recv_payload(client, aliases[i], object.group, object.object, payload,
                                                       sizeof payload);
                if (len < 0) len = 0;
                printf("client: group %llu: %.*s\n", (unsigned long long)object.group, (int)len, payload);
                received++;
            }
        }
    }

    moq_session_free(client);
    moq_session_free(server);
    printf("%s: %d of %d objects\n", received == OBJECTS ? "ok" : "failed", received, OBJECTS);
    return received == OBJECTS ? 0 : 1;
}
