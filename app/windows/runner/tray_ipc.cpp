#include "tray_ipc.h"

#include <tlhelp32.h>

#include <string_view>

namespace tray_ipc {
namespace {

constexpr const char* kActions[] = {"", "open", "pair", "check_update",
                                   "toggle_render_mode", "quit", "restored", "unavailable"};

std::vector<BYTE> UserOf(HANDLE process) {
  HANDLE token;
  if (!OpenProcessToken(process, TOKEN_QUERY, &token)) return {};
  DWORD bytes = 0;
  GetTokenInformation(token, TokenUser, nullptr, 0, &bytes);
  std::vector<BYTE> user(bytes);
  if (!GetTokenInformation(token, TokenUser, user.data(), bytes, &bytes)) user.clear();
  CloseHandle(token);
  return user;
}

PSID Sid(const std::vector<BYTE>& user) {
  return reinterpret_cast<const TOKEN_USER*>(user.data())->User.Sid;
}

std::wstring Scope() {
  std::wstring key = Directory() + L"|";
  std::wstring profile(GetEnvironmentVariableW(L"APPDATA", nullptr, 0), L'\0');
  GetEnvironmentVariableW(L"APPDATA", profile.data(), static_cast<DWORD>(profile.size()));
  key += profile.c_str();
  CharLowerBuffW(key.data(), static_cast<DWORD>(key.size()));
  auto user = UserOf(GetCurrentProcess());
  if (!user.empty()) {
    key.append(reinterpret_cast<const wchar_t*>(Sid(user)), GetLengthSid(Sid(user)) / sizeof(wchar_t));
  }
  return std::to_wstring(std::hash<std::wstring>{}(key));
}

}  // namespace

const std::wstring& Directory() {
  static const auto dir = [] {
    std::wstring path(32768, L'\0');
    path.resize(GetModuleFileNameW(nullptr, path.data(), static_cast<DWORD>(path.size())));
    return path.substr(0, path.find_last_of(L'\\') + 1);
  }();
  return dir;
}

const std::wstring& InstanceId() {
  static const auto scope = Scope();
  return scope;
}

bool HostStopped() {
  const auto node = Directory() + L"data\\node\\node.exe";
  HANDLE snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
  if (snapshot == INVALID_HANDLE_VALUE) return false;
  PROCESSENTRY32W entry{sizeof(entry)};
  bool stopped = true;
  for (BOOL more = Process32FirstW(snapshot, &entry); more; more = Process32NextW(snapshot, &entry)) {
    if (_wcsicmp(entry.szExeFile, L"node.exe")) continue;
    HANDLE process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, FALSE, entry.th32ProcessID);
    if (!process) continue;
    DWORD length = 32768;
    std::wstring path(length, L'\0');
    if (QueryFullProcessImageNameW(process, 0, path.data(), &length) &&
        !_wcsicmp(path.c_str(), node.c_str()) && WaitForSingleObject(process, 0) == WAIT_TIMEOUT) {
      const auto user = UserOf(process);
      const auto self = UserOf(GetCurrentProcess());
      stopped = !user.empty() && !self.empty() && !EqualSid(Sid(user), Sid(self));
    }
    CloseHandle(process);
    if (!stopped) break;
  }
  if (stopped && GetLastError() != ERROR_NO_MORE_FILES) stopped = false;
  CloseHandle(snapshot);
  return stopped;
}

static const std::wstring& Property() {
  static const auto name = L"DshGoDesktop-" + InstanceId();
  return name;
}

void SetDiscoverable(HWND window, bool active) {
  if (active) SetPropW(window, Property().c_str(), reinterpret_cast<HANDLE>(1));
  else RemovePropW(window, Property().c_str());
}

bool IsDiscoverable(HWND window) {
  return GetPropW(window, Property().c_str()) != nullptr;
}

static bool BringFirstWindowForward() {
  HWND window = nullptr;
  while ((window = FindWindowExW(nullptr, window, L"FLUTTER_RUNNER_WIN32_WINDOW", nullptr))) {
    if (!IsDiscoverable(window)) continue;
    auto peer = OpenPeer(window, L"dsh_go.exe");
    if (!peer) continue;
    DWORD_PTR reply = 0;
    const bool shown = SendMessageTimeoutW(window, kBringForward, 0, 0,
        SMTO_ABORTIFHUNG | SMTO_BLOCK | SMTO_ERRORONEXIT, 500, &reply) && reply == 1 &&
        WaitForSingleObject(peer, 0) == WAIT_TIMEOUT && IsDiscoverable(window) && IsWindowVisible(window);
    CloseHandle(peer);
    if (shown) return true;
  }
  return false;
}

bool AcquireOrForward(HANDLE* mutex, DWORD timeout_ms) {
  const auto name = L"Local\\" + Property();
  const auto until = GetTickCount64() + timeout_ms;
  for (;;) {
    *mutex = CreateMutexW(nullptr, FALSE, name.c_str());
    if (!*mutex) return false;
    if (GetLastError() != ERROR_ALREADY_EXISTS) return true;
    // Never keep the old named object alive across a retry.
    CloseHandle(*mutex);
    *mutex = nullptr;
    if (BringFirstWindowForward()) return true;
    if (GetTickCount64() >= until) return false;
    Sleep(100);
  }
}

HANDLE OpenPeer(HWND window, const wchar_t* filename) {
  DWORD pid = 0;
  if (!GetWindowThreadProcessId(window, &pid)) return nullptr;
  HANDLE peer = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, FALSE, pid);
  if (!peer) return nullptr;
  DWORD len = 32768;
  std::wstring path(len, L'\0');
  static const auto self = UserOf(GetCurrentProcess());
  const auto user = UserOf(peer);
  if (WaitForSingleObject(peer, 0) == WAIT_TIMEOUT && !user.empty() && !self.empty() &&
      EqualSid(Sid(user), Sid(self)) &&
      QueryFullProcessImageNameW(peer, 0, path.data(), &len) &&
      CompareStringOrdinal(path.c_str(), -1, (Directory() + filename).c_str(), -1, TRUE) == CSTR_EQUAL) {
    return peer;
  }
  CloseHandle(peer);
  return nullptr;
}

HWND FindTray() {
  HWND hwnd = FindWindowW(kWindowClass, InstanceId().c_str());
  HANDLE peer = OpenPeer(hwnd, L"dsh_go_tray.exe");
  if (!peer) return nullptr;
  CloseHandle(peer);
  return hwnd;
}

LRESULT ActionId(const std::string& key) {
  for (size_t i = 1; i < ARRAYSIZE(kActions); ++i) {
    if (key == kActions[i]) return static_cast<LRESULT>(i);
  }
  return 0;
}

bool PayloadBytes(size_t chars, DWORD* bytes) {
  if (chars > MAXDWORD / sizeof(wchar_t)) return false;
  *bytes = static_cast<DWORD>(chars * sizeof(wchar_t));
  return true;
}

// A UTF-16 locale, tooltip and (action id, disabled, label) records. NUL terminates
// strings, not lines: translated menu text never needs quoting or escaping.
static LRESULT Exchange(HWND ui, Request request, const Menu* menu) {
  std::wstring payload;
  if (menu) {
    payload += menu->auto_start ? L'1' : L'0';
    payload += menu->locale + L'\0';
    payload += menu->tooltip + L'\0';
    for (const auto& item : menu->items) {
      payload += static_cast<wchar_t>(item.separator ? 0 : ActionId(item.key));
      payload += static_cast<wchar_t>(item.disabled);
      payload += item.label + L'\0';
    }
  }
  COPYDATASTRUCT data{static_cast<ULONG_PTR>(request), 0, payload.data()};
  if (!PayloadBytes(payload.size(), &data.cbData)) return 0;
  HWND tray = FindWindowW(kWindowClass, InstanceId().c_str());
  HANDLE peer = OpenPeer(tray, L"dsh_go_tray.exe");
  if (!peer) return 0;
  DWORD pid = GetCurrentProcessId();
  if (request == Request::kUiReleasing) {
    data.cbData = sizeof(pid);
    data.lpData = &pid;
  }
  DWORD_PTR reply = 0;
  const UINT timeout = request == Request::kUiReleasing ? 200 : 1000;
  const bool received = SendMessageTimeoutW(tray, WM_COPYDATA, reinterpret_cast<WPARAM>(ui),
      reinterpret_cast<LPARAM>(&data), SMTO_ABORTIFHUNG | SMTO_BLOCK, timeout, &reply) != 0;
  const bool handoff = request == Request::kUiReleasing || request == Request::kUiReleaseConfirm ||
                       request == Request::kQuitCancel || request == Request::kRegister;
  DWORD owner = 0;
  const bool valid = !handoff || (WaitForSingleObject(peer, 0) == WAIT_TIMEOUT &&
      GetWindowThreadProcessId(tray, &owner) && owner == GetProcessId(peer));
  CloseHandle(peer);
  return received && valid ? static_cast<LRESULT>(reply) : 0;
}

LRESULT Send(HWND ui, Request request, const Menu* menu) {
  const auto reply = Exchange(ui, request, menu);
  if (request == Request::kUiReleasing || request == Request::kUiReleaseConfirm) return reply == 1;
  return reply;
}

bool QuitTray(HWND ui) {
  if (!FindTray() || Send(ui, Request::kQuit) == 1) return true;
  // The peer may be finishing a shell callback or exiting after a late ACK.
  Sleep(100);
  return !FindTray() || Send(ui, Request::kQuit) == 1 || !FindTray();
}

std::string Registration::Release(HWND ui) {
  if (Pending()) return "lost";
  const auto reply = Exchange(ui, Request::kUiReleasing, nullptr);
  if (reply == 1) return "accepted";
  if (reply == kReleaseRefused) return "refused";
  pending_register_ = true;
  return "lost";
}

bool Registration::CancelRelease(HWND ui) {
  const bool cancelled = Send(ui, Request::kUiReleaseCancel) == 1;
  if (!cancelled) pending_register_ = true;
  return cancelled;
}

bool Registration::CancelQuit(HWND ui) {
  pending_quit_cancel_ = Send(ui, Request::kQuitCancel) != 1;
  return !pending_quit_cancel_;
}

bool Registration::Recover(HWND ui) {
  // Registration repairs a release handoff, but cannot undo a pending Quit.
  if (pending_quit_cancel_) {
    if (!CancelQuit(ui)) return false;
    pending_register_ = true;
  }
  if (!pending_register_ || Send(ui, Request::kRegister, &menu) != 1) return false;
  pending_register_ = false;
  return true;
}

bool DecodeMenu(const COPYDATASTRUCT& data, Menu* menu) {
  if (!data.lpData || data.cbData < 4 || data.cbData % sizeof(wchar_t)) return false;
  std::wstring_view rest(static_cast<const wchar_t*>(data.lpData), data.cbData / sizeof(wchar_t));
  auto read = [&rest](std::wstring* text) {
    auto end = rest.find(L'\0');
    if (end == rest.npos) return false;
    text->assign(rest.substr(0, end));
    rest.remove_prefix(end + 1);
    return true;
  };
  if (rest.front() != L'0' && rest.front() != L'1') return false;
  menu->auto_start = rest.front() == L'1';
  rest.remove_prefix(1);
  if (!read(&menu->locale) || !read(&menu->tooltip)) return false;
  while (!rest.empty()) {
    if (rest.size() < 3 || rest[0] > ActionId("quit") || rest[1] > 1) return false;
    WindowsTrayMenuItem item{kActions[rest[0]], L"", rest[0] == 0, rest[1] != 0};
    rest.remove_prefix(2);
    if (!read(&item.label)) return false;
    menu->items.push_back(std::move(item));
  }
  return !menu->items.empty();
}

std::string TakeAction(HWND ui) {
  const auto id = static_cast<size_t>(Send(ui, Request::kTake));
  return id < ARRAYSIZE(kActions) ? kActions[id] : "";
}

bool StartTray(HWND ui, const Menu& menu) {
  // Without the bundled CLI a cold tray cannot perform an explicit quit.
  const auto node = Directory() + L"data\\node\\node.exe";
  if (GetFileAttributesW(node.c_str()) == INVALID_FILE_ATTRIBUTES) return false;
  if (!FindTray()) {
    const auto exe = Directory() + L"dsh_go_tray.exe";
    STARTUPINFOW si{sizeof(si)};
    PROCESS_INFORMATION pi{};
    if (!CreateProcessW(exe.c_str(), nullptr, nullptr, nullptr, FALSE, 0, nullptr,
                        Directory().c_str(), &si, &pi)) return false;
    CloseHandle(pi.hThread);
    WaitForInputIdle(pi.hProcess, 1500);
    CloseHandle(pi.hProcess);
  }
  return Send(ui, Request::kRegister, &menu) != 0;
}

void ShowUi(HWND ui) {
  ShowWindowAsync(ui, IsIconic(ui) ? SW_RESTORE : SW_SHOW);
  SetForegroundWindow(ui);
}

}  // namespace tray_ipc
