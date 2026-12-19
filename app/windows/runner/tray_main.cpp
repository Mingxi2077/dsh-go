#include "tray_ipc.h"

#include <algorithm>
#include <deque>

#include "render_config.h"

namespace {
using namespace tray_ipc;

// Keep Host state (including its authorization material) inside Node. This
// dispatches only the installed CLI's stop verb, never install/start/serve.
HANDLE StartStopHost() {
  const auto node = Directory() + L"data\\node\\node.exe";
  std::wstring cmd = L"\"" + node + LR"js(" -e "
const fs=require('fs'), path=require('path');
const root=path.join(require('os').homedir(),'.dsh-go');
const state=path.join(root,'host','state.json'), live=path.join(root,'agents','host.json');
if(!fs.existsSync(state))process.exit(0);
const read=file=>JSON.parse(fs.readFileSync(file,'utf8'));
if(fs.existsSync(live) && read(live).program?.toLowerCase()!==process.execPath.toLowerCase())process.exit(0);
const hash=read(state).current.hash;
if(!/^[0-9a-f]{16}$/.test(hash))throw Error('Invalid host version');
const entry=path.join(root,'host','versions',hash,'bin','dsh-go-agents.js');
import(require('url').pathToFileURL(entry).href).then(()=>{
  if(!fs.existsSync(path.join(root,'host','stop')))process.exitCode=1;
});
" stop)js";
  STARTUPINFOW si{sizeof(si)};
  PROCESS_INFORMATION pi{};
  if (!CreateProcessW(node.c_str(), cmd.data(), nullptr, nullptr, FALSE, CREATE_NO_WINDOW,
                      nullptr, Directory().c_str(), &si, &pi)) return nullptr;
  CloseHandle(pi.hThread);
  return pi.hProcess;
}

class Tray {
 public:
  ~Tray() {
    if (stop_) CloseHandle(stop_);
    if (process_) CloseHandle(process_);
    if (launch_) CloseHandle(launch_);
  }

  LRESULT RequestFrom(HWND hwnd, HWND sender, const COPYDATASTRUCT& data) {
    const auto request = static_cast<Request>(data.dwData);
    if (request == Request::kStopTray || request == Request::kStopping) {
      auto helper = OpenPeer(sender, L"dsh_go_tray.exe");
      if (!helper) return 0;
      CloseHandle(helper);
      if (request == Request::kStopping) return quitting_ ? 1 : 2;
      Act("quit");
      return 1;
    }
    if (request == Request::kRegister) {
      auto peer = OpenPeer(sender, L"dsh_go.exe");
      if (!peer) return 0;
      if (stop_ || !Update(hwnd, data)) {
        CloseHandle(peer);
        return 0;
      }
      if (process_) CloseHandle(process_);
      if (launch_) CloseHandle(launch_);
      launch_ = nullptr;
      process_ = peer;
      ui_ = sender;
      KillTimer(hwnd, 1);
      // Only a verified peer with a fully applied menu may reclaim a timed-out handoff.
      ResumeDelivery();
      return 1;
    }
    if (sender != ui_ || !OwnsUi()) return 0;
    if (request == Request::kUiReleaseCancel) {
      ResumeDelivery();
      return icon_.IsActive();
    }
    if (request == Request::kUiReleaseConfirm) {
      return releasing_ && !quitting_ && icon_.IsActive() && !IsWindowVisible(ui_);
    }
    if (request == Request::kQuitBegin) {
      if (!quitting_) BeginQuit(hwnd);
      return 1;
    }
    if (request == Request::kQuitCancel) {
      if (stop_) return 0;
      releasing_ = false;
      CancelQuit(hwnd);
      return 1;
    }
    if (stop_ || (releasing_ && request != Request::kQuit)) return 0;
    switch (request) {
      case Request::kUpdate:
        return Update(hwnd, data);
      case Request::kTake: {
        if (pending_.empty()) return 0;
        auto action = pending_.front();
        pending_.pop_front();
        return action;
      }
      case Request::kUiReleasing:
        if (data.cbData != sizeof(DWORD) || !data.lpData ||
            *static_cast<const DWORD*>(data.lpData) != GetProcessId(process_) ||
            !icon_.IsActive()) return 0;
        if (!pending_.empty() || quitting_ || IsWindowVisible(ui_)) return kReleaseRefused;
        // Retain the actual process handle, not a reusable PID, until the next registration.
        releasing_ = true;
        return 1;
      case Request::kQuit:
        PostQuitMessage(0);
        return 1;
      default:
        return 0;
    }
  }

  void Act(const std::string& key) {
    if (quitting_) {
      if (key == "open") reopen_ = true;
      return;
    }
    bool status = key == "unavailable" || key == "restored";
    if (key == "quit") BeginQuit(FindTray());
    if (!releasing_ && OwnsUi()) {
      if (!status && !quitting_) ShowUi(ui_);
      pending_.push_back(ActionId(key));
      PostMessageW(ui_, kActionReady, 0, 0);
      return;
    }
    if (status) return;
    if (quitting_) {
      if (Running(launch_) || (releasing_ && OwnsUi())) pending_.push_back(ActionId(key));
      return;
    }
    if (!Running(launch_)) LaunchUi(releasing_ && Running(process_) ? GetProcessId(process_) : 0);
    if (key != "open") pending_.push_back(ActionId(key));
  }

  bool AwaitingRegistration() const { return !quitting_ && !icon_.IsActive(); }

  void CheckQuit(HWND hwnd) {
    // Poll without blocking Explorer callbacks or the stop helper's status query.
    if (!quitting_) return;
    if (!stop_) {
      if (Running(launch_) || OwnsUi()) {
        if (GetTickCount64() >= stop_deadline_) CancelQuit(hwnd);
        return;
      }
      pending_.clear();
      stop_ = StartStopHost();
      if (!stop_) return CancelQuit(hwnd);
      stop_deadline_ = (std::min)(GetTickCount64(), stop_deadline_) + kColdStopMs;
      return;
    }
    if (Running(stop_)) {
      if (GetTickCount64() < stop_deadline_) return;
      // Only the exact CLI process created above, never a Host found by PID.
      TerminateProcess(stop_, 1);
      return CancelQuit(hwnd);
    }
    DWORD code = 1;
    if (!GetExitCodeProcess(stop_, &code) || code != 0) return CancelQuit(hwnd);
    if (HostStopped()) {
      KillTimer(hwnd, 2);
      PostQuitMessage(0);
    } else if (GetTickCount64() >= stop_deadline_) {
      CancelQuit(hwnd);
    }
  }

  void ReopenAfterExit() {
    if (reopen_) LaunchUi(GetCurrentProcessId());
  }

  WindowsTray icon_;

 private:
  void ResumeDelivery() {
    releasing_ = false;
    if (!pending_.empty()) PostMessageW(ui_, kActionReady, 0, 0);
  }
  void BeginQuit(HWND hwnd) {
    quitting_ = true;
    stop_deadline_ = GetTickCount64() + kUiQuitMs;
    SetTimer(hwnd, 2, 100, nullptr);
  }
  void LaunchUi(DWORD exiting_pid) {
    const auto exe = Directory() + L"dsh_go.exe";
    auto cmd = L"\"" + exe + L"\"" + render_config::WaitPidArgument(exiting_pid);
    STARTUPINFOW si{sizeof(si)};
    PROCESS_INFORMATION pi{};
    if (!CreateProcessW(exe.c_str(), cmd.data(), nullptr, nullptr, FALSE, 0,
                        nullptr, Directory().c_str(), &si, &pi)) return;
    CloseHandle(pi.hThread);
    if (launch_) CloseHandle(launch_);
    launch_ = pi.hProcess;
  }
  static bool Running(HANDLE process) {
    return process && WaitForSingleObject(process, 0) == WAIT_TIMEOUT;
  }
  void CancelQuit(HWND hwnd) {
    KillTimer(hwnd, 2);
    if (stop_) CloseHandle(stop_);
    stop_ = nullptr;
    quitting_ = false;
    if (!pending_.empty() && pending_.back() == ActionId("quit")) pending_.pop_back();
    icon_.SetToolTip(L"DSH Go: Host shutdown failed. Try Quit again.");
    if (reopen_) {
      reopen_ = false;
      Act("open");
    }
  }
  bool OwnsUi() const {
    DWORD pid = 0;
    return Running(process_) && GetWindowThreadProcessId(ui_, &pid) &&
           pid == GetProcessId(process_);
  }
  bool Update(HWND hwnd, const COPYDATASTRUCT& data) {
    Menu menu;
    if (!DecodeMenu(data, &menu)) return false;
    auto_start_ = menu.auto_start;
    if (!menu.locale.empty()) {
      SetThreadUILanguage(LANGIDFROMLCID(LocaleNameToLCID(menu.locale.c_str(), 0)));
    }
    if (icon_.IsActive()) return icon_.SetMenu(menu.items) && icon_.SetToolTip(menu.tooltip);
    return icon_.Init(hwnd, Directory() + L"data\\flutter_assets\\desktop\\app_icon.ico",
                      menu.tooltip, menu.items, [this](const auto& key) { Act(key); });
  }
  HWND ui_ = nullptr;
  HANDLE process_ = nullptr;
  HANDLE launch_ = nullptr;
  HANDLE stop_ = nullptr;
  ULONGLONG stop_deadline_ = 0;
  bool auto_start_ = false;
  bool releasing_ = false;
  bool quitting_ = false;
  bool reopen_ = false;
  std::deque<LRESULT> pending_;
};

LRESULT CALLBACK WindowProc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
  if (msg == WM_NCCREATE) {
    auto args = reinterpret_cast<CREATESTRUCTW*>(lp);
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, reinterpret_cast<LONG_PTR>(args->lpCreateParams));
  }
  auto tray = reinterpret_cast<Tray*>(GetWindowLongPtrW(hwnd, GWLP_USERDATA));
  if (tray) {
    if (msg == WM_COPYDATA && lp) {
      return tray->RequestFrom(hwnd, reinterpret_cast<HWND>(wp), *reinterpret_cast<COPYDATASTRUCT*>(lp));
    }
    if (msg == WM_TIMER && wp == 2) tray->CheckQuit(hwnd);
    if (msg == WM_TIMER && wp == 1 && tray->AwaitingRegistration()) PostQuitMessage(1);
    if (msg == WM_CLOSE) return 0;
    if (msg == WM_DESTROY) PostQuitMessage(0);
    if (auto result = tray->icon_.HandleMessage(hwnd, msg, wp, lp)) return *result;
  }
  return DefWindowProcW(hwnd, msg, wp, lp);
}
}  // namespace

int APIENTRY wWinMain(HINSTANCE instance, HINSTANCE, wchar_t* args, int) {
  if (wcscmp(args, L"--stop-tray") == 0) {
    HANDLE target = OpenPeer(FindTray(), L"dsh_go_tray.exe");
    if (!target) return 0;
    HWND sender = CreateWindowW(L"STATIC", nullptr, WS_POPUP, 0, 0, 0, 0, nullptr, nullptr, instance, nullptr);
    bool ok = sender && Send(sender, Request::kStopTray);
    DWORD code = 1;
    const auto until = GetTickCount64() + kStopTrayMs;
    while (ok && GetTickCount64() < until) {
      if (WaitForSingleObject(target, 250) == WAIT_OBJECT_0) {
        GetExitCodeProcess(target, &code);
        break;
      }
      if (Send(sender, Request::kStopping) == 2) break;
    }
    if (sender) DestroyWindow(sender);
    CloseHandle(target);
    return static_cast<int>(code);
  }
  const auto name = L"Local\\DshGoTray-" + InstanceId();
  HANDLE mutex = CreateMutexW(nullptr, FALSE, name.c_str());
  if (!mutex) return 1;
  if (GetLastError() == ERROR_ALREADY_EXISTS) {
    CloseHandle(mutex);
    return 0;
  }
  SetEnvironmentVariableW(render_config::kAnglePlatformEnv, nullptr);
  WNDCLASSW wc{};
  wc.hInstance = instance;
  wc.lpfnWndProc = WindowProc;
  wc.lpszClassName = kWindowClass;
  if (!RegisterClassW(&wc)) return 1;
  Tray tray;
  // A hidden top-level window receives Explorer's TaskbarCreated broadcast.
  HWND hwnd = CreateWindowExW(WS_EX_TOOLWINDOW, kWindowClass, InstanceId().c_str(), WS_POPUP,
                              0, 0, 0, 0, nullptr, nullptr, instance, &tray);
  if (!hwnd) return 1;
  SetTimer(hwnd, 1, 5000, nullptr);  // No orphan if the launching UI failed before registration.
  MSG msg{};
  while (GetMessageW(&msg, nullptr, 0, 0) > 0) {
    TranslateMessage(&msg);
    DispatchMessageW(&msg);
  }
  tray.icon_.Destroy();
  DestroyWindow(hwnd);
  CloseHandle(mutex);
  tray.ReopenAfterExit();
  return static_cast<int>(msg.wParam);
}
