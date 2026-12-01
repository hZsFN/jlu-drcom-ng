/* lifecycle.h - shared sidecar/shutdown-flag helpers for drcomd and C tests. */
#ifndef DRCOMD_LIFECYCLE_H
#define DRCOMD_LIFECYCLE_H

#include "platform.h"

#include <stdio.h>
#include <string.h>

#ifdef _WIN32
#include <io.h>
#define DRCOM_INLINE __inline
#else
#include <unistd.h>
#define DRCOM_INLINE inline
#endif

enum {
    DRCOM_SHUTDOWN_NONE = 0,
    DRCOM_SHUTDOWN_TRAY_QUIT = 1,
    DRCOM_SHUTDOWN_API = 2,
    DRCOM_SHUTDOWN_SIGNAL = 3
};

static DRCOM_INLINE const char *drcom_shutdown_reason_name(int reason)
{
    switch (reason) {
    case DRCOM_SHUTDOWN_TRAY_QUIT: return "tray_quit";
    case DRCOM_SHUTDOWN_API:       return "api_shutdown";
    case DRCOM_SHUTDOWN_SIGNAL:    return "signal";
    default:                       return "";
    }
}

static DRCOM_INLINE void drcom_sidecar_path(const char *config_path, const char *filename,
                                        char *out, size_t cap)
{
    if (!out || cap == 0) return;
    out[0] = '\0';
    if (!filename) return;
    if (!config_path || !config_path[0]) {
        snprintf(out, cap, "%s", filename);
        return;
    }
    snprintf(out, cap, "%s", config_path);
    char *sep1 = strrchr(out, '\\');
    char *sep2 = strrchr(out, '/');
    char *sep = sep1 > sep2 ? sep1 : sep2;
    if (sep) {
        size_t prefix = (size_t)(sep + 1 - out);
        if (prefix < cap) {
            snprintf(sep + 1, cap - prefix, "%s", filename);
        }
    } else {
        snprintf(out, cap, "%s", filename);
    }
}

static DRCOM_INLINE FILE *drcom_open_utf8(const char *path, const char *mode)
{
    if (!path || !path[0]) return NULL;
#ifdef _WIN32
    WCHAR wpath[MAX_PATH * 2];
    WCHAR wmode[16];
    if (MultiByteToWideChar(CP_UTF8, 0, path, -1, wpath, (int)ARRAYSIZE(wpath)) > 0 &&
        MultiByteToWideChar(CP_UTF8, 0, mode, -1, wmode, (int)ARRAYSIZE(wmode)) > 0) {
        return _wfopen(wpath, wmode);
    }
#endif
    return fopen(path, mode);
}

static DRCOM_INLINE void drcom_clear_shutdown_flag(const char *flag_path)
{
    if (!flag_path || !flag_path[0]) return;
#ifdef _WIN32
    WCHAR wpath[MAX_PATH * 2];
    if (MultiByteToWideChar(CP_UTF8, 0, flag_path, -1, wpath, (int)ARRAYSIZE(wpath)) > 0) {
        if (!DeleteFileW(wpath)) {
            _wunlink(wpath);
        }
        return;
    }
    _unlink(flag_path);
#else
    unlink(flag_path);
#endif
}

static DRCOM_INLINE int drcom_write_shutdown_flag(const char *flag_path, int reason,
                                              int api_port, unsigned long pid,
                                              double wall_seconds)
{
    if (!flag_path || !flag_path[0] || reason == DRCOM_SHUTDOWN_NONE) return -1;
    const char *rname = drcom_shutdown_reason_name(reason);
    if (!rname[0]) return -1;

    char tmp_path[1088];
    snprintf(tmp_path, sizeof tmp_path, "%s.tmp", flag_path);

    FILE *f = drcom_open_utf8(tmp_path, "wb");
    if (!f) {
        f = drcom_open_utf8(flag_path, "wb");
        if (!f) return -1;
        fprintf(f,
                "{\"intentional\":true,\"reason\":\"%s\",\"api_port\":%d,"
                "\"pid\":%lu,\"timestamp\":%.3f}\n",
                rname, api_port, pid, wall_seconds);
        fflush(f);
        fclose(f);
        return 0;
    }
    fprintf(f,
            "{\"intentional\":true,\"reason\":\"%s\",\"api_port\":%d,"
            "\"pid\":%lu,\"timestamp\":%.3f}\n",
            rname, api_port, pid, wall_seconds);
    fflush(f);
    fclose(f);

#ifdef _WIN32
    WCHAR wtmp[MAX_PATH * 2], wdst[MAX_PATH * 2];
    if (MultiByteToWideChar(CP_UTF8, 0, tmp_path, -1, wtmp, (int)ARRAYSIZE(wtmp)) > 0 &&
        MultiByteToWideChar(CP_UTF8, 0, flag_path, -1, wdst, (int)ARRAYSIZE(wdst)) > 0) {
        if (MoveFileExW(wtmp, wdst, MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)) {
            return 0;
        }
        DeleteFileW(wtmp);
    }
    if (rename(tmp_path, flag_path) == 0) return 0;
    remove(tmp_path);
    return -1;
#else
    if (rename(tmp_path, flag_path) == 0) return 0;
    unlink(tmp_path);
    return -1;
#endif
}

static DRCOM_INLINE unsigned long drcom_current_pid(void)
{
#ifdef _WIN32
    return (unsigned long)GetCurrentProcessId();
#else
    return (unsigned long)getpid();
#endif
}

#endif /* DRCOMD_LIFECYCLE_H */
