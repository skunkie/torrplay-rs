// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

#include <math.h>
#include <mpv/client.h>
#include <mpv/render.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifdef _WIN32
#include <fcntl.h>
#include <io.h>
#include <malloc.h>
#include <windows.h>
#else
#include <poll.h>
#include <signal.h>
#include <unistd.h>
#endif

enum { LONG_EDGE = 1280, SHORT_EDGE = 720, FRAME_BYTES = LONG_EDGE * SHORT_EDGE * 4 };
enum { VIDEO_SIZE = 1, VIDEO_ROTATION, APPLY_ROTATION };

static void fit_frame(int64_t width, int64_t height, int size[2])
{
    int max_width = width >= height ? LONG_EDGE : SHORT_EDGE;
    int max_height = width >= height ? SHORT_EDGE : LONG_EDGE;
    if (width > max_width || height > max_height) {
        if (width * max_height > height * max_width) {
            height = height * max_width / width;
            width = max_width;
        } else {
            width = width * max_height / height;
            height = max_height;
        }
    }
    size[0] = width > 0 ? (int)width : 1;
    size[1] = height > 0 ? (int)height : 1;
}

static int64_t integer_param(const mpv_event_property *property, const char *key)
{
    if (property->format == MPV_FORMAT_NODE) {
        const mpv_node *node = property->data;
        if (node->format == MPV_FORMAT_NODE_MAP) {
            const mpv_node_list *params = node->u.list;
            for (int i = 0; i < params->num; i++) {
                const mpv_node *value = &params->values[i];
                if (value->format == MPV_FORMAT_INT64 && !strcmp(params->keys[i], key)) {
                    return value->u.int64;
                }
            }
        }
    }
    return -1;
}

static int update_size(const mpv_event_property *property, int size[2])
{
    int64_t width = integer_param(property, "dw");
    int64_t height = integer_param(property, "dh");
    if (width <= 0 || height <= 0 || width > INT32_MAX || height > INT32_MAX) {
        return 0;
    }
    fit_frame(width, height, size);
    return 1;
}

static int write_frame(unsigned char *frame, const int size[2], size_t stride)
{
    unsigned char header[] = {
        (unsigned char)(size[0] & 255), (unsigned char)(size[0] >> 8),
        (unsigned char)(size[1] & 255), (unsigned char)(size[1] >> 8),
    };
    if (fwrite(header, sizeof header, 1, stdout) != 1) {
        return 0;
    }
    size_t row_bytes = (size_t)size[0] * 4;
    for (int y = 0; y < size[1]; y++) {
        unsigned char *row = frame + y * stride;
        for (size_t alpha = 3; alpha < row_bytes; alpha += 4) {
            row[alpha] = 255;
        }
        if (fwrite(row, row_bytes, 1, stdout) != 1) {
            return 0;
        }
    }
    return fflush(stdout) != EOF;
}

static void check(int result)
{
    if (result < 0) {
        fprintf(stderr, "mpv surface: %s\n", mpv_error_string(result));
        exit(EXIT_FAILURE);
    }
}

static void apply_rotation(mpv_handle *mpv, int rotation)
{
    // libmpv's software output does not rotate pixels. Apply rotation to
    // the video before mpv composites subtitles and other on-screen text.
    char filters[320];
    const char *filter = "format=rotate=0";
    switch (rotation) {
    case 0:
        break;
    case 90:
        filter = "format=rotate=0,lavfi=[transpose=clock]";
        break;
    case 180:
        filter = "format=rotate=0,lavfi=[hflip,vflip]";
        break;
    case 270:
        filter = "format=rotate=0,lavfi=[transpose=cclock]";
        break;
    default:
        // Rotate square pixels. Limit the intermediate image as well as
        // the published frame so very wide sample aspects stay bounded.
        snprintf(filters, sizeof filters,
                 "format=rotate=0,lavfi=["
                 "scale=w='max(2,min(1280,trunc(oh*dar/2)*2))':"
                 "h='max(2,trunc(min(min(ih,720),1280/dar)/2)*2)',setsar=1,"
                 "rotate=%d*PI/180:ow=rotw(%d*PI/180):oh=roth(%d*PI/180)]",
                 rotation, rotation, rotation);
        filter = filters;
        break;
    }
    const char *command[] = {"no-osd", "vf", "set", filter, NULL};
    check(mpv_command_async(mpv, APPLY_ROTATION, command));
}

#ifdef _WIN32
static HANDLE connect_owner(const char *name, unsigned long parent_pid)
{
    HANDLE pipe = CreateNamedPipeA(
        name, PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
        PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
        1, 8192, 8192, 0, NULL);
    if (pipe == INVALID_HANDLE_VALUE) {
        return pipe;
    }
    HANDLE event = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (!event) {
        CloseHandle(pipe);
        return INVALID_HANDLE_VALUE;
    }
    ULONGLONG deadline = GetTickCount64() + 3000;
    ULONGLONG now;
    while ((now = GetTickCount64()) < deadline) {
        if (!ResetEvent(event)) {
            break;
        }
        OVERLAPPED connection = {.hEvent = event};
        DWORD error = ConnectNamedPipe(pipe, &connection) ? ERROR_SUCCESS : GetLastError();
        if (error == ERROR_IO_PENDING) {
            DWORD bytes;
            if (WaitForSingleObject(event, (DWORD)(deadline - now)) != WAIT_OBJECT_0) {
                CancelIoEx(pipe, &connection);
                GetOverlappedResult(pipe, &connection, &bytes, TRUE);
                break;
            }
            error = GetOverlappedResult(pipe, &connection, &bytes, FALSE)
                ? ERROR_SUCCESS : GetLastError();
        }
        if (error == ERROR_SUCCESS || error == ERROR_PIPE_CONNECTED) {
            ULONG client_pid;
            if (GetNamedPipeClientProcessId(pipe, &client_pid) && client_pid == parent_pid) {
                CloseHandle(event);
                return pipe;
            }
        } else if (error != ERROR_NO_DATA) {
            break;
        }
        // Keep the listener available to the parent after an unexpected peer.
        DisconnectNamedPipe(pipe);
    }
    CloseHandle(event);
    CloseHandle(pipe);
    return INVALID_HANDLE_VALUE;
}
#endif

int main(int argc, char **argv)
{
    if (argc == 2 && !strcmp(argv[1], "--version")) {
        printf("libmpv client API %lu\n", mpv_client_api_version());
        return EXIT_SUCCESS;
    }
#ifdef _WIN32
    // The parent gives us an unpredictable pipe name over inherited stdin.
    // The connected IPC handle is handed to mpv without opening a listener.
    char nonce[34] = {0}, ipc_name[sizeof("\\\\.\\pipe\\torrplayer-") + 32];
    if (argc != 5 || _setmode(_fileno(stdout), _O_BINARY) == -1 ||
        !fgets(nonce, sizeof nonce, stdin) || nonce[32] != '\n' ||
        strspn(nonce, "0123456789abcdef") != 32) {
        return EXIT_FAILURE;
    }
    nonce[32] = 0;
    snprintf(ipc_name, sizeof ipc_name, "\\\\.\\pipe\\torrplayer-%s", nonce);
    char *pid_end;
    unsigned long parent_pid = strtoul(argv[4], &pid_end, 10);
    if (!parent_pid || *pid_end) {
        return EXIT_FAILURE;
    }
    HANDLE ipc = connect_owner(ipc_name, parent_pid);
    if (ipc == INVALID_HANDLE_VALUE) {
        return EXIT_FAILURE;
    }
    char ipc_argument[32];
    snprintf(ipc_argument, sizeof ipc_argument, "handle://%llu",
             (unsigned long long)(uintptr_t)ipc);
    // Keep stdin open to detect the parent disappearing.
    HANDLE owner = (HANDLE)_get_osfhandle(_fileno(stdin));
#else
    if (argc != 4 || signal(SIGPIPE, SIG_IGN) == SIG_ERR) {
        return EXIT_FAILURE;
    }
#endif

    mpv_handle *mpv = mpv_create();
    if (!mpv) {
        return EXIT_FAILURE;
    }
    check(mpv_set_option_string(mpv, "config", "no"));
    check(mpv_set_option_string(mpv, "ytdl", "no"));
    check(mpv_set_option_string(mpv, "vo", "libmpv"));
    check(mpv_set_option_string(mpv, "vf", "format=rotate=0"));
#ifdef _WIN32
    check(mpv_set_option_string(mpv, "input-ipc-client", ipc_argument));
#else
    check(mpv_set_option_string(mpv, "input-ipc-client", "fd://0"));
#endif
    check(mpv_set_option_string(mpv, "idle", "yes"));
    check(mpv_set_option_string(mpv, "keep-open", "yes"));
    check(mpv_set_option_string(mpv, "volume-max", "100"));
    check(mpv_set_option_string(mpv, "start", argv[1]));
    check(mpv_set_option_string(mpv, "volume", argv[2]));
    check(mpv_set_option_string(mpv, "mute", argv[3]));
    check(mpv_initialize(mpv));
    check(mpv_observe_property(mpv, VIDEO_SIZE, "video-out-params", MPV_FORMAT_NODE));
    check(mpv_observe_property(mpv, VIDEO_ROTATION, "video-params", MPV_FORMAT_NODE));

    mpv_render_context *renderer = NULL;
    mpv_render_param settings[] = {
        {MPV_RENDER_PARAM_API_TYPE, MPV_RENDER_API_TYPE_SW},
        {0, NULL},
    };
    check(mpv_render_context_create(&renderer, mpv, settings));
#ifdef _WIN32
    unsigned char *frame = _aligned_malloc(FRAME_BYTES, 64);
#else
    unsigned char *frame = aligned_alloc(64, FRAME_BYTES);
#endif
    if (!frame) {
        mpv_render_context_free(renderer);
        mpv_terminate_destroy(mpv);
        return EXIT_FAILURE;
    }

    int size[2] = {1, 1};
    size_t stride = 64;
    int has_video = 0, rotation = 0, rotation_known = 0, rotation_pending = 0;
    double expected_aspect = 0;
    mpv_render_param target[] = {
        {MPV_RENDER_PARAM_SW_SIZE, size},
        {MPV_RENDER_PARAM_SW_FORMAT, "bgr0"},
        {MPV_RENDER_PARAM_SW_STRIDE, &stride},
        {MPV_RENDER_PARAM_SW_POINTER, frame},
        {0, NULL},
    };

    // Load commands must wait for the render context. Otherwise mpv can try
    // to open its video output before libmpv has a render target.
    int failed = fputc('R', stdout) == EOF || fflush(stdout) == EOF;
#ifdef _WIN32
    while (!failed && PeekNamedPipe(owner, NULL, 0, NULL, NULL, NULL)) {
        Sleep(5);
#else
    struct pollfd output = {.fd = STDOUT_FILENO};
    while (!failed && poll(&output, 1, 5) <= 0) {
#endif
        mpv_event *event;
        int geometry_changed = 0;
        while ((event = mpv_wait_event(mpv, 0))->event_id != MPV_EVENT_NONE) {
            if (event->event_id == MPV_EVENT_SHUTDOWN) {
                goto done;
            }
            if (event->event_id == MPV_EVENT_END_FILE) {
                const mpv_event_end_file *end = event->data;
                if (end->reason == MPV_END_FILE_REASON_ERROR) {
                    fprintf(stderr, "mpv surface playback failed: %s\n", mpv_error_string(end->error));
                    failed = 1;
                    goto done;
                }
            }
            if (event->event_id == MPV_EVENT_COMMAND_REPLY &&
                event->reply_userdata == APPLY_ROTATION) {
                check(event->error);
                rotation_pending--;
            }
            if (event->event_id == MPV_EVENT_PROPERTY_CHANGE) {
                const mpv_event_property *property = event->data;
                if (event->reply_userdata == VIDEO_SIZE) {
                    has_video = update_size(property, size);
                    stride = ((size_t)size[0] * 4 + 63) & ~(size_t)63;
                    geometry_changed = 1;
                } else if (event->reply_userdata == VIDEO_ROTATION) {
                    int64_t angle = integer_param(property, "rotate");
                    rotation_known = angle >= 0 && angle < 360;
                    expected_aspect = 0;
                    if (rotation_known) {
                        int64_t width = integer_param(property, "dw");
                        int64_t height = integer_param(property, "dh");
                        if (angle && width > 0 && height > 0) {
                            double radians = (double)angle * (acos(-1.0) / 180.0);
                            double c = fabs(cos(radians)), s = fabs(sin(radians));
                            expected_aspect = (c * (double)width + s * (double)height) / (s * (double)width + c * (double)height);
                        }
                        if (angle != rotation) {
                            apply_rotation(mpv, (int)angle);
                            rotation = (int)angle;
                            rotation_pending++;
                        }
                    }
                }
            }
        }
        if (!(mpv_render_context_update(renderer) & MPV_RENDER_UPDATE_FRAME) &&
            !(has_video && geometry_changed)) {
            continue;
        }

        check(mpv_render_context_render(renderer, target));
        // The command reply can precede the new output geometry.
        double expected_width = expected_aspect * size[1];
        // Normalization and bounded output both round to whole pixels.
        double tolerance = 2 * (1 + expected_aspect) + expected_width * 0.02;
        if (has_video && rotation_known && !rotation_pending &&
            (!expected_aspect || fabs(size[0] - expected_width) <= tolerance) &&
            !write_frame(frame, size, stride)) {
            break;
        }
    }

done:
#ifdef _WIN32
    _aligned_free(frame);
#else
    free(frame);
#endif
    mpv_render_context_free(renderer);
    mpv_terminate_destroy(mpv);
    return failed ? EXIT_FAILURE : EXIT_SUCCESS;
}
