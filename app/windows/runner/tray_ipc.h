#pragma once

#include "windows_tray.h"

namespace tray_ipc {

// WM_COPYDATA is confined to the interactive desktop. Only sibling executables
// under the same user/profile participate. No caller-supplied launch path.
// Dart bounds Host stop at 78s. Allow the UI to unwind, then a full cold
// stop if the owner disappears. installer.iss gives the helper another 5s.
constexpr DWORD kUiQuitMs = 82000;
constexpr DWORD kColdStopMs = 35000;
constexpr DWORD kHelperSlackMs = 8000;
constexpr DWORD kStopTrayMs = kUiQuitMs + kColdStopMs + kHelperSlackMs;
constexpr DWORD kAcquireMs = kUiQuitMs + 3000;
constexpr LRESULT kReleaseRefused = 2;
constexpr UINT kBringForward = WM_APP + 104;
constexpr UINT kActionReady = WM_APP + 103;
constexpr wchar_t kWindowClass[] = L"DshGoTrayWindow";
enum class Request : ULONG_PTR { kRegister = 1, kUpdate, kTake, kUiReleasing, kQuit, kStopTray,
                                   kUiReleaseCancel, kUiReleaseConfirm, kQuitCancel, kStopping, kQuitBegin };

struct Menu {
  std::wstring tooltip;
  bool auto_start = false;
  std::vector<WindowsTrayMenuItem> items;
  std::wstring locale;
};

struct Registration {
  Menu menu;
  bool pending_register_ = false;
  bool pending_quit_cancel_ = false;
  bool Pending() const { return pending_register_ || pending_quit_cancel_; }
  std::string Release(HWND ui);
  bool CancelQuit(HWND ui);
  bool CancelRelease(HWND ui);
  bool Recover(HWND ui);
};

const std::wstring& Directory();
const std::wstring& InstanceId();
bool HostStopped();
bool PayloadBytes(size_t chars, DWORD* bytes);
void SetDiscoverable(HWND window, bool active);
bool IsDiscoverable(HWND window);
// Success with null mutex means the live owner acknowledged the open request.
bool AcquireOrForward(HANDLE* mutex, DWORD timeout_ms = kAcquireMs);
HANDLE OpenPeer(HWND window, const wchar_t* filename);
HWND FindTray();
bool QuitTray(HWND ui);
bool StartTray(HWND ui, const Menu& menu);
LRESULT Send(HWND ui, Request request, const Menu* menu = nullptr);
bool DecodeMenu(const COPYDATASTRUCT& data, Menu* menu);
LRESULT ActionId(const std::string& key);
std::string TakeAction(HWND ui);
void ShowUi(HWND ui);

}  // namespace tray_ipc
