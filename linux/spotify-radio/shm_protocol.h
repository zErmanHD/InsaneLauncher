// SPDX-License-Identifier: GPL-3.0-or-later
#ifndef INSANE_SPOTIFY_SHM_PROTOCOL_H
#define INSANE_SPOTIFY_SHM_PROTOCOL_H

#include <stdint.h>
#include "spotify_radio.h"

#ifdef __cplusplus
extern "C" {
#endif

#define INSANE_SR_SHM_MAGIC   0x52534E49544F5053ULL /* "SPOTINSR" */
#define INSANE_SR_SHM_VERSION 1u
#define INSANE_SR_CMD_CAP     32u
#define INSANE_SR_ART_DIM     256u
#define INSANE_SR_ART_BYTES   (INSANE_SR_ART_DIM * INSANE_SR_ART_DIM * 4u)

/*
 * Shared-memory bridge between vodka.exe (under Proton/Wine) and the native
 * Linux PipeWire/MPRIS companion daemon (`insane-spotify-radio`).
 *
 * Layout is strictly repr(C) with explicit padding and must match
 * `apps/larp/src/spotify_radio.rs`.
 */
typedef struct insane_sr_shm {
    uint64_t magic;
    uint32_t version;
    uint32_t struct_size;

    /* Game -> Daemon lifecycle & pause state (atomic u32/u64 accesses). */
    uint32_t game_alive;
    uint32_t paused;
    uint64_t game_heartbeat;

    /* Game -> Daemon state snapshot (seqlock: odd = writing, even = stable). */
    uint32_t state_seq;
    uint32_t _pad0;
    sr_state state;

    /* Game -> Daemon SPSC command ring (SR_NEXT=1, SR_PREVIOUS=2, SR_TOGGLE=3). */
    uint32_t cmd_write;
    uint32_t cmd_read;
    uint32_t cmd_ring[INSANE_SR_CMD_CAP];

    /* Daemon -> Game readiness & track metadata (seqlock). */
    uint32_t daemon_ready;
    uint32_t info_seq;
    sr_info info;

    /* Daemon -> Game premultiplied RGBA8 Spotify logo (written once before daemon_ready=1). */
    uint32_t logo_width;
    uint32_t logo_height;
    uint8_t logo_rgba[INSANE_SR_ART_BYTES];

    /* Daemon -> Game premultiplied RGBA8 live album cover (seqlock). */
    uint32_t art_seq;
    uint32_t art_valid;
    uint64_t art_revision;
    uint32_t art_width;
    uint32_t art_height;
    uint8_t art_rgba[INSANE_SR_ART_BYTES];
} insane_sr_shm;

#ifdef __cplusplus
}
#endif

#endif
