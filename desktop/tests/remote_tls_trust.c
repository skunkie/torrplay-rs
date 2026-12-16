// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

#include <gio/gio.h>
#include <stdlib.h>

// WebKitGTK does not use SSL_CERT_FILE. Supply the fixture CA to GIO inside
// the app and its WebKit helpers, leaving GIO's certificate verification active.
__attribute__((constructor))
static void configure_fixture_trust(void)
{
    const char *path = getenv("TORRPLAY_SMOKE_CA");
    if (path == NULL)
        return;

    GError *error = NULL;
    GTlsDatabase *database = g_tls_file_database_new(path, &error);
    if (database == NULL)
        g_error("Could not load the remote smoke CA: %s", error->message);

    g_tls_backend_set_default_database(g_tls_backend_get_default(), database);
    g_object_unref(database);
}
