/*
 * Unit tests for native tray wake-up and intentional shutdown signaling.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "../lifecycle.h"
#ifdef _WIN32
#include "../tray.h"
#endif

static int checks = 0;
static int failures = 0;

static void check(int cond, const char *what)
{
    checks++;
    printf("[%s] %s\n", cond ? " OK " : "FAIL", what);
    if (!cond) failures++;
}

static int file_contains(const char *path, const char *needle)
{
    FILE *f = fopen(path, "rb");
    if (!f) return 0;
    char buf[1024];
    size_t n = fread(buf, 1, sizeof buf - 1, f);
    fclose(f);
    buf[n] = '\0';
    return strstr(buf, needle) != NULL;
}

int main(void)
{
    char out[256];
    drcom_sidecar_path("C:\\Users\\demo\\JLU-DrCOM-NG\\config.json",
                       "core-shutdown.flag", out, sizeof out);
    check(strcmp(out, "C:\\Users\\demo\\JLU-DrCOM-NG\\core-shutdown.flag") == 0,
          "sidecar path preserves Windows directory");

    drcom_sidecar_path("/tmp/jlu-drcom-ng/config.json",
                       "core-shutdown.flag", out, sizeof out);
    check(strcmp(out, "/tmp/jlu-drcom-ng/core-shutdown.flag") == 0,
          "sidecar path preserves POSIX directory");

    drcom_sidecar_path("config.json", "core-shutdown.flag", out, sizeof out);
    check(strcmp(out, "core-shutdown.flag") == 0,
          "sidecar path handles bare filename");

    char flag_path[512];
#ifdef _WIN32
    const char *tmp = getenv("TEMP");
    if (!tmp || !tmp[0]) tmp = ".";
    snprintf(flag_path, sizeof flag_path, "%s\\drcomd-test-shutdown-%lu.flag",
             tmp, drcom_current_pid());
#else
    snprintf(flag_path, sizeof flag_path, "/tmp/drcomd-test-shutdown-%lu.flag",
             drcom_current_pid());
#endif
    drcom_clear_shutdown_flag(flag_path);

    check(drcom_write_shutdown_flag(flag_path, DRCOM_SHUTDOWN_TRAY_QUIT,
                                    61441, 4242UL, 1700000123.5) == 0,
          "write_shutdown_flag succeeds for tray_quit");
    check(file_contains(flag_path, "\"intentional\":true"),
          "shutdown flag marks intentional=true");
    check(file_contains(flag_path, "\"reason\":\"tray_quit\""),
          "shutdown flag records tray_quit reason");
    check(file_contains(flag_path, "\"api_port\":61441"),
          "shutdown flag records api_port");
    check(file_contains(flag_path, "\"pid\":4242"),
          "shutdown flag records pid");

    drcom_clear_shutdown_flag(flag_path);
    check(!file_contains(flag_path, "intentional"),
          "clear_shutdown_flag removes existing flag file");

    check(drcom_write_shutdown_flag(flag_path, DRCOM_SHUTDOWN_API,
                                    61449, 777UL, 1700000456.0) == 0,
          "write_shutdown_flag succeeds for api_shutdown");
    check(file_contains(flag_path, "\"reason\":\"api_shutdown\""),
          "shutdown flag records api_shutdown reason");
    drcom_clear_shutdown_flag(flag_path);

#ifdef _WIN32
    WCHAR ev_name[128];
    swprintf(ev_name, ARRAYSIZE(ev_name), L"Local\\JLU-DrCOM-NG-TestWake-%lu",
             GetCurrentProcessId());

    check(tray_wake_existing_ui_with(ev_name, NULL, 0) == 0,
          "wake returns 0 when no UI wake event exists");

    HANDLE h_evt = CreateEventW(NULL, FALSE, FALSE, ev_name);
    check(h_evt != NULL, "created isolated test wake event");
    if (h_evt) {
        check(WaitForSingleObject(h_evt, 0) == WAIT_TIMEOUT,
              "wake event starts unsignaled");
        check(tray_wake_existing_ui_with(ev_name, NULL, 0) == 1,
              "wake returns 1 when existing UI wake event is open");
        check(WaitForSingleObject(h_evt, 0) == WAIT_OBJECT_0,
              "wake signals existing UI wake event");
        CloseHandle(h_evt);
    }

    check(tray_wake_existing_ui_with(ev_name, NULL, 0) == 0,
          "wake returns 0 again after UI closes wake event");
#endif

    printf("\n%d checks, %d failure(s)\n", checks, failures);
    return failures ? 1 : 0;
}
