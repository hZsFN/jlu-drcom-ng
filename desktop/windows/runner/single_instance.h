#ifndef RUNNER_SINGLE_INSTANCE_H_
#define RUNNER_SINGLE_INSTANCE_H_

#include <windows.h>

#include <cstring>

namespace drcom_runner {

inline constexpr wchar_t kSingleInstanceMutexGlobal[] =
    L"Global\\JLU-DrCOM-NG-SingleInstance";
inline constexpr wchar_t kSingleInstanceMutexLocal[] =
    L"Local\\JLU-DrCOM-NG-SingleInstance";
inline constexpr wchar_t kWakeEventGlobal[] =
    L"Global\\JLU-DrCOM-NG-WakeUI";
inline constexpr wchar_t kWakeEventLocal[] =
    L"Local\\JLU-DrCOM-NG-WakeUI";
inline constexpr wchar_t kWakeMessageName[] = L"JLU-DrCOM-NG-WakeUI";

struct UiWindowMatch {
  HWND hwnd = nullptr;
  DWORD pid = 0;
};

inline BOOL CALLBACK EnumUiWindowProc(HWND hwnd, LPARAM lparam) {
  auto* match = reinterpret_cast<UiWindowMatch*>(lparam);
  wchar_t cls[128] = {};
  wchar_t title[256] = {};
  if (::GetClassNameW(hwnd, cls, 128) <= 0) {
    return TRUE;
  }
  if (::wcscmp(cls, L"FLUTTER_RUNNER_WIN32_WINDOW") != 0) {
    return TRUE;
  }
  if (::GetWindowTextW(hwnd, title, 256) <= 0) {
    return TRUE;
  }
  if (::wcsncmp(title, L"JLU DrCOM", 9) == 0 ||
      ::wcscmp(title, L"jlu_drcom_app") == 0) {
    DWORD pid = 0;
    ::GetWindowThreadProcessId(hwnd, &pid);
    match->hwnd = hwnd;
    match->pid = pid;
    return FALSE;
  }
  return TRUE;
}

inline HANDLE CreateSingleInstanceMutex(bool* already_running) {
  if (already_running) {
    *already_running = false;
  }
  const wchar_t* names[2] = {
      kSingleInstanceMutexGlobal,
      kSingleInstanceMutexLocal,
  };
  for (const wchar_t* name : names) {
    ::SetLastError(0);
    HANDLE handle = ::CreateMutexW(nullptr, FALSE, name);
    DWORD err = ::GetLastError();
    if (handle != nullptr) {
      if (already_running && err == ERROR_ALREADY_EXISTS) {
        *already_running = true;
      }
      return handle;
    }
    if (err == ERROR_ACCESS_DENIED) {
      // Another session/integrity process holds the global mutex.
      if (already_running) {
        *already_running = true;
      }
      return nullptr;
    }
  }
  return nullptr;
}

inline HANDLE CreateWakeEvent() {
  const wchar_t* names[2] = {kWakeEventGlobal, kWakeEventLocal};
  for (const wchar_t* name : names) {
    HANDLE handle = ::CreateEventW(nullptr, FALSE, FALSE, name);
    if (handle != nullptr) {
      return handle;
    }
  }
  return nullptr;
}

inline bool WakeExistingInstance() {
  const wchar_t* names[2] = {kWakeEventGlobal, kWakeEventLocal};
  bool woken = false;
  for (const wchar_t* name : names) {
    HANDLE handle = ::OpenEventW(EVENT_MODIFY_STATE, FALSE, name);
    if (handle != nullptr) {
      if (::SetEvent(handle)) {
        woken = true;
      }
      ::CloseHandle(handle);
      break;
    }
  }

  UiWindowMatch match;
  ::EnumWindows(EnumUiWindowProc, reinterpret_cast<LPARAM>(&match));
  if (match.hwnd != nullptr) {
    if (match.pid != 0) {
      ::AllowSetForegroundWindow(match.pid);
    }
    UINT wake_msg = ::RegisterWindowMessageW(kWakeMessageName);
    if (wake_msg != 0) {
      ::PostMessageW(match.hwnd, wake_msg, 0, 0);
    }
    ::ShowWindow(match.hwnd, ::IsIconic(match.hwnd) ? SW_RESTORE : SW_SHOW);
    ::SetForegroundWindow(match.hwnd);
    woken = true;
  }
  return woken;
}

}  // namespace drcom_runner

#endif  // RUNNER_SINGLE_INSTANCE_H_
