-- SPDX-FileCopyrightText: 2026 TorrPlay
--
-- SPDX-License-Identifier: MIT

CREATE TABLE torrents (
    id TEXT PRIMARY KEY,
    info_hash BLOB NOT NULL CHECK (length(info_hash) = 20),
    created_at_ns INTEGER NOT NULL CHECK (created_at_ns >= 0),
    desired_state TEXT NOT NULL CHECK (desired_state IN ('started', 'paused')),
    configuration_version INTEGER NOT NULL CHECK (configuration_version >= 1),
    storage_mode TEXT NOT NULL DEFAULT 'memory' CHECK (storage_mode IN ('memory', 'disk')),
    magnet_uri TEXT,
    desired_storage_mode TEXT NOT NULL DEFAULT 'memory'
        CHECK (desired_storage_mode IN ('memory', 'disk')),
    title TEXT,
    kind TEXT CHECK (kind IN ('movie', 'series', 'other')),
    year INTEGER CHECK (year BETWEEN 1800 AND 2200),
    description TEXT,
    imdb_id TEXT CHECK (imdb_id GLOB 'tt[0-9]*'),
    CONSTRAINT torrents_info_hash_key UNIQUE (info_hash)
) STRICT;

CREATE TABLE torrent_metainfo (
    torrent_id TEXT PRIMARY KEY REFERENCES torrents (id) ON DELETE CASCADE,
    bytes BLOB NOT NULL
) STRICT;

CREATE TABLE settings (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    version INTEGER NOT NULL CHECK (version >= 1),
    piece_wait_seconds INTEGER CHECK (piece_wait_seconds >= 0),
    idle_reader_timeout_seconds INTEGER CHECK (idle_reader_timeout_seconds >= 0),
    idle_reader_limit_per_torrent INTEGER CHECK (idle_reader_limit_per_torrent >= 0),
    idle_reader_limit INTEGER CHECK (idle_reader_limit >= 0),
    drain_period_seconds INTEGER CHECK (drain_period_seconds >= 0),
    peer_limit INTEGER CHECK (peer_limit >= 0),
    cache_capacity_bytes INTEGER CHECK (cache_capacity_bytes >= 0),
    background_downloads_enabled INTEGER CHECK (background_downloads_enabled IN (0, 1)),
    dlna_enabled INTEGER CHECK (dlna_enabled IN (0, 1)),
    dlna_name TEXT,
    dht_enabled INTEGER CHECK (dht_enabled IN (0, 1)),
    log_level TEXT CHECK (log_level IN ('error', 'warn', 'info', 'debug', 'trace')),
    temporary_idle_seconds INTEGER CHECK (temporary_idle_seconds >= 0),
    temporary_torrent_limit INTEGER CHECK (temporary_torrent_limit >= 0),
    temporary_progress_seconds INTEGER CHECK (temporary_progress_seconds >= 0),
    temporary_grace_seconds INTEGER CHECK (temporary_grace_seconds BETWEEN 0 AND 86400),
    additional_trackers TEXT NOT NULL DEFAULT '[]'
) STRICT;

CREATE TABLE runs (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    clean_shutdown INTEGER NOT NULL CHECK (clean_shutdown IN (0, 1))
) STRICT;

CREATE TABLE torrent_categories (
    torrent_id TEXT NOT NULL REFERENCES torrents (id) ON DELETE CASCADE,
    position INTEGER NOT NULL CHECK (position >= 0),
    name TEXT NOT NULL,
    PRIMARY KEY (torrent_id, position),
    CONSTRAINT torrent_categories_torrent_id_name_key UNIQUE (torrent_id, name)
) STRICT;

CREATE TABLE torrent_genres (
    torrent_id TEXT NOT NULL REFERENCES torrents (id) ON DELETE CASCADE,
    position INTEGER NOT NULL CHECK (position >= 0),
    name TEXT NOT NULL,
    PRIMARY KEY (torrent_id, position),
    CONSTRAINT torrent_genres_torrent_id_name_key UNIQUE (torrent_id, name)
) STRICT;

CREATE TABLE torrent_posters (
    torrent_id TEXT PRIMARY KEY REFERENCES torrents (id) ON DELETE CASCADE,
    media_type TEXT NOT NULL
        CHECK (media_type IN ('image/avif', 'image/gif', 'image/jpeg', 'image/png', 'image/webp')),
    digest BLOB NOT NULL CHECK (length(digest) = 32),
    updated_at_ns INTEGER NOT NULL CHECK (updated_at_ns >= 0),
    bytes BLOB NOT NULL
) STRICT;

CREATE TABLE profiles (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    created_at_ns INTEGER NOT NULL CHECK (created_at_ns >= 0),
    kind TEXT NOT NULL DEFAULT 'person' CHECK (kind IN ('person', 'device')),
    CONSTRAINT profiles_name_key UNIQUE (name)
) STRICT;

CREATE TABLE profile_avatars (
    profile_id TEXT PRIMARY KEY REFERENCES profiles (id) ON DELETE CASCADE,
    media_type TEXT NOT NULL
        CHECK (media_type IN ('image/avif', 'image/gif', 'image/jpeg', 'image/png', 'image/webp')),
    digest BLOB NOT NULL CHECK (length(digest) = 32),
    updated_at_ns INTEGER NOT NULL CHECK (updated_at_ns >= 0),
    bytes BLOB NOT NULL
) STRICT;

CREATE TABLE progress (
    profile_id TEXT NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    torrent_id TEXT NOT NULL REFERENCES torrents (id) ON DELETE CASCADE,
    file_id TEXT NOT NULL,
    position_ms INTEGER NOT NULL CHECK (position_ms >= 0),
    duration_ms INTEGER NOT NULL CHECK (duration_ms > 0 AND position_ms <= duration_ms),
    viewed_at_ns INTEGER CHECK (viewed_at_ns >= 0),
    updated_at_ns INTEGER NOT NULL CHECK (updated_at_ns >= 0),
    PRIMARY KEY (profile_id, torrent_id, file_id)
) STRICT;

CREATE TABLE up_next_dismissals (
    profile_id TEXT NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    up_next_entry_id TEXT NOT NULL,
    torrent_id TEXT NOT NULL REFERENCES torrents (id) ON DELETE CASCADE,
    dismissed_at_ns INTEGER NOT NULL CHECK (dismissed_at_ns >= 0),
    PRIMARY KEY (profile_id, up_next_entry_id)
) STRICT;

CREATE TABLE credentials (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    password_hash TEXT,
    password_updated_at_ns INTEGER CHECK (password_updated_at_ns >= 0),
    signing_key BLOB NOT NULL CHECK (length(signing_key) = 32),
    CHECK ((password_hash IS NULL) = (password_updated_at_ns IS NULL))
) STRICT;

CREATE TABLE media_server (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    udn TEXT NOT NULL
) STRICT;

CREATE TABLE title_progress (
    profile_id TEXT NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    title_key TEXT NOT NULL,
    position_ms INTEGER NOT NULL CHECK (position_ms >= 0),
    duration_ms INTEGER NOT NULL CHECK (duration_ms > 0 AND position_ms <= duration_ms),
    viewed_at_ns INTEGER CHECK (viewed_at_ns >= 0),
    updated_at_ns INTEGER NOT NULL CHECK (updated_at_ns >= 0),
    torrent_id TEXT,
    file_id TEXT,
    CHECK ((torrent_id IS NULL) = (file_id IS NULL)),
    PRIMARY KEY (profile_id, title_key)
) STRICT;

CREATE TABLE temporary_progress (
    profile_id TEXT NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    info_hash BLOB NOT NULL CHECK (length(info_hash) = 20),
    file_id TEXT NOT NULL,
    position_ms INTEGER NOT NULL CHECK (position_ms >= 0),
    duration_ms INTEGER NOT NULL CHECK (duration_ms > 0 AND position_ms <= duration_ms),
    viewed_at_ns INTEGER CHECK (viewed_at_ns >= 0),
    updated_at_ns INTEGER NOT NULL CHECK (updated_at_ns >= 0),
    PRIMARY KEY (profile_id, info_hash, file_id)
) STRICT;

CREATE TABLE access_tokens (
    id TEXT PRIMARY KEY,
    secret_digest BLOB NOT NULL CHECK (length(secret_digest) = 32),
    name TEXT NOT NULL,
    scope TEXT NOT NULL CHECK (scope IN ('api', 'playback', 'metrics')),
    created_at_ns INTEGER NOT NULL CHECK (created_at_ns >= 0),
    expires_at_ns INTEGER CHECK (expires_at_ns >= 0),
    last_used_at_ns INTEGER CHECK (last_used_at_ns >= 0),
    CONSTRAINT access_tokens_secret_digest_key UNIQUE (secret_digest)
) STRICT;

CREATE TABLE progress_revisions (
    profile_id TEXT NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    info_hash BLOB NOT NULL CHECK (length(info_hash) = 20),
    file_id TEXT NOT NULL,
    revision TEXT NOT NULL,
    touched_at_ns INTEGER NOT NULL CHECK (touched_at_ns >= 0),
    temporary INTEGER NOT NULL DEFAULT 0 CHECK (temporary IN (0, 1)),
    PRIMARY KEY (profile_id, info_hash, file_id)
) STRICT;

CREATE TABLE progress_revision_epoch (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    epoch BLOB NOT NULL CHECK (length(epoch) = 16)
) STRICT;

CREATE TABLE torrent_progress_epochs (
    info_hash BLOB PRIMARY KEY CHECK (length(info_hash) = 20),
    epoch BLOB NOT NULL CHECK (length(epoch) = 16),
    torrent_id TEXT REFERENCES torrents (id) ON DELETE CASCADE,
    absent_since_ns INTEGER CHECK (absent_since_ns >= 0)
) STRICT;

CREATE INDEX torrents_created_at_ns_id_idx ON torrents (created_at_ns, id);

CREATE INDEX progress_torrent_id_idx ON progress (torrent_id);

CREATE INDEX up_next_dismissals_torrent_id_idx ON up_next_dismissals (torrent_id);

CREATE UNIQUE INDEX profiles_kind_device_key ON profiles (kind) WHERE kind = 'device';

CREATE INDEX progress_revisions_torrent_idx ON progress_revisions (info_hash);

CREATE INDEX torrent_progress_epochs_torrent_idx ON torrent_progress_epochs (torrent_id);

CREATE INDEX temporary_progress_revisions_by_age
        ON progress_revisions (touched_at_ns) WHERE temporary = 1;

INSERT INTO progress_revision_epoch (id, epoch) VALUES (1, randomblob(16));

CREATE TABLE progress_save_receipts (
    profile_id TEXT NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    scope TEXT NOT NULL,
    info_hash BLOB NOT NULL CHECK (length(info_hash) = 20),
    save_id TEXT NOT NULL,
    input BLOB NOT NULL,
    outcome BLOB NOT NULL,
    applied INTEGER NOT NULL CHECK (applied IN (0, 1)),
    expires_at_ms INTEGER NOT NULL,
    PRIMARY KEY (profile_id, scope, save_id)
) STRICT;

CREATE INDEX progress_save_receipts_expiry_idx ON progress_save_receipts (expires_at_ms);
CREATE INDEX progress_save_receipts_torrent_idx ON progress_save_receipts (info_hash);

CREATE TABLE progress_save_clock (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    pruned_through_ms INTEGER NOT NULL
) STRICT;
INSERT INTO progress_save_clock VALUES (1, 0);
