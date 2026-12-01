#include "flutter_window.h"

#include <flutter/standard_method_codec.h>

#include <optional>

#include "flutter/generated_plugin_registrant.h"
#include "single_instance.h"

FlutterWindow::FlutterWindow(const flutter::DartProject& project)
    : project_(project) {}

FlutterWindow::~FlutterWindow() {
  StopWakeListener();
}

DWORD WINAPI FlutterWindow::WakeThreadProc(LPVOID param) {
  auto* self = static_cast<FlutterWindow*>(param);
  if (!self) {
    return 0;
  }
  HANDLE handles[2] = {self->stop_wake_event_, self->wake_event_};
  while (true) {
    DWORD rc = ::WaitForMultipleObjects(2, handles, FALSE, INFINITE);
    if (rc == WAIT_OBJECT_0 + 1) {
      HWND hwnd = self->GetHandle();
      if (hwnd != nullptr && self->wake_message_ != 0) {
        ::PostMessageW(hwnd, self->wake_message_, 0, 0);
      }
    } else {
      break;
    }
  }
  return 0;
}

void FlutterWindow::StartWakeListener() {
  if (wake_thread_ != nullptr) {
    return;
  }
  wake_message_ = ::RegisterWindowMessageW(drcom_runner::kWakeMessageName);
  wake_event_ = drcom_runner::CreateWakeEvent();
  if (wake_event_ == nullptr) {
    return;
  }
  stop_wake_event_ = ::CreateEventW(nullptr, TRUE, FALSE, nullptr);
  if (stop_wake_event_ == nullptr) {
    ::CloseHandle(wake_event_);
    wake_event_ = nullptr;
    return;
  }
  wake_thread_ = ::CreateThread(nullptr, 0, WakeThreadProc, this, 0, nullptr);
  if (wake_thread_ == nullptr) {
    ::CloseHandle(stop_wake_event_);
    ::CloseHandle(wake_event_);
    stop_wake_event_ = nullptr;
    wake_event_ = nullptr;
  }
}

void FlutterWindow::StopWakeListener() {
  if (stop_wake_event_ != nullptr) {
    ::SetEvent(stop_wake_event_);
  }
  if (wake_thread_ != nullptr) {
    ::WaitForSingleObject(wake_thread_, 1500);
    ::CloseHandle(wake_thread_);
    wake_thread_ = nullptr;
  }
  if (stop_wake_event_ != nullptr) {
    ::CloseHandle(stop_wake_event_);
    stop_wake_event_ = nullptr;
  }
  if (wake_event_ != nullptr) {
    ::CloseHandle(wake_event_);
    wake_event_ = nullptr;
  }
}

bool FlutterWindow::OnCreate() {
  if (!Win32Window::OnCreate()) {
    return false;
  }

  RECT frame = GetClientArea();

  // The size here must match the window dimensions to avoid unnecessary surface
  // creation / destruction in the startup path.
  flutter_controller_ = std::make_unique<flutter::FlutterViewController>(
      frame.right - frame.left, frame.bottom - frame.top, project_);
  // Ensure that basic setup of the controller was successful.
  if (!flutter_controller_->engine() || !flutter_controller_->view()) {
    return false;
  }
  RegisterPlugins(flutter_controller_->engine());
  lifecycle_channel_ =
      std::make_unique<flutter::MethodChannel<flutter::EncodableValue>>(
          flutter_controller_->engine()->messenger(), "jlu_drcom/lifecycle",
          &flutter::StandardMethodCodec::GetInstance());
  StartWakeListener();
  SetChildContent(flutter_controller_->view()->GetNativeWindow());

  flutter_controller_->engine()->SetNextFrameCallback([&]() {
    this->Show();
  });

  // Flutter can complete the first frame before the "show window" callback is
  // registered. The following call ensures a frame is pending to ensure the
  // window is shown. It is a no-op if the first frame hasn't completed yet.
  flutter_controller_->ForceRedraw();

  return true;
}

void FlutterWindow::OnDestroy() {
  StopWakeListener();
  lifecycle_channel_.reset();
  if (flutter_controller_) {
    flutter_controller_ = nullptr;
  }

  Win32Window::OnDestroy();
}

LRESULT
FlutterWindow::MessageHandler(HWND hwnd, UINT const message,
                              WPARAM const wparam,
                              LPARAM const lparam) noexcept {
  if (wake_message_ != 0 && message == wake_message_) {
    ::ShowWindow(hwnd, ::IsIconic(hwnd) ? SW_RESTORE : SW_SHOW);
    ::SetForegroundWindow(hwnd);
    if (lifecycle_channel_) {
      lifecycle_channel_->InvokeMethod("wake", nullptr);
    }
    return 0;
  }

  // Give Flutter, including plugins, an opportunity to handle window messages.
  if (flutter_controller_) {
    std::optional<LRESULT> result =
        flutter_controller_->HandleTopLevelWindowProc(hwnd, message, wparam,
                                                      lparam);
    if (result) {
      return *result;
    }
  }

  switch (message) {
    case WM_FONTCHANGE:
      flutter_controller_->engine()->ReloadSystemFonts();
      break;
  }

  return Win32Window::MessageHandler(hwnd, message, wparam, lparam);
}
