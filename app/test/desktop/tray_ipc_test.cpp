// Build as dsh_go.exe in an isolated test installation next to the real
// dsh_go_tray.exe. USERPROFILE and APPDATA must point at the test home.
#include "tray_ipc.h"
#include "render_config.h"
// Run the real tray window procedure under a delayed reply, without adding
// a test switch to the shipping executable.
#include "../../windows/runner/tray_main.cpp"

#include <cstdio>

using namespace tray_ipc;

#define CHECK(expr) do { if (!(expr)) { std::fprintf(stderr, "FAIL line %d: %s (%lu)\n", \
  __LINE__, #expr, GetLastError()); return 1; } } while (false)

namespace {
HANDLE Launch(const wchar_t* args, const wchar_t* name = L"dsh_go_tray.exe") {
  const auto exe = Directory() + name;
  auto cmd = L"\"" + exe + L"\" " + args;
  STARTUPINFOW si{sizeof(si)};
  PROCESS_INFORMATION pi{};
  if (!CreateProcessW(exe.c_str(), cmd.data(), nullptr, nullptr, FALSE, 0, nullptr,
                      nullptr, &si, &pi)) return nullptr;
  CloseHandle(pi.hThread);
  return pi.hProcess;
}

bool Succeeded(HANDLE process) {
  DWORD code = 1;
  if (WaitForSingleObject(process, 10000) == WAIT_OBJECT_0) GetExitCodeProcess(process, &code);
  CloseHandle(process);
  return code == 0;
}

LRESULT CALLBACK TestWindow(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
  if (msg == kBringForward && IsDiscoverable(hwnd)) {
    ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    return IsWindowVisible(hwnd);
  }
  return DefWindowProcW(hwnd, msg, wp, lp);
}

std::wstring EventName(DWORD pid) {
  return L"Local\\DshGoTrayTest-" + InstanceId() + L"-" + std::to_wstring(pid);
}
LRESULT CALLBACK DelayedProc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
  static bool delay_release = true;
  static bool refuse_cancel = false;
  if (msg == WM_APP + 1) {
    auto* tray = reinterpret_cast<Tray*>(GetWindowLongPtrW(hwnd, GWLP_USERDATA));
    tray->Act("open");
    tray->Act("open");
    refuse_cancel = true;
    HANDLE resume = OpenEventW(SYNCHRONIZE, FALSE, EventName(GetCurrentProcessId()).c_str());
    ReplyMessage(resume != nullptr);
    if (resume) {
      WaitForSingleObject(resume, 6000);
      CloseHandle(resume);
    }
    return 0;
  }
  if (refuse_cancel && msg == WM_COPYDATA &&
      reinterpret_cast<COPYDATASTRUCT*>(lp)->dwData == static_cast<ULONG_PTR>(Request::kQuitCancel)) {
    refuse_cancel = false;
    return 2;  // Nonzero is not an affirmative ACK.
  }
  const auto reply = WindowProc(hwnd, msg, wp, lp);
  if (delay_release && msg == WM_COPYDATA && reply == 1 &&
      reinterpret_cast<COPYDATASTRUCT*>(lp)->dwData == static_cast<ULONG_PTR>(Request::kUiReleasing)) {
    // Both SendMessageTimeout calls expire while the provisional latch is set.
    delay_release = false;
    Sleep(1800);
    reinterpret_cast<Tray*>(GetWindowLongPtrW(hwnd, GWLP_USERDATA))->Act("quit");
  }
  return reply;
}

int DelayedTray(DWORD parent) {
  Tray tray;
  WNDCLASSW wc{};
  wc.hInstance = GetModuleHandleW(nullptr);
  wc.lpfnWndProc = DelayedProc;
  wc.lpszClassName = kWindowClass;
  CHECK(RegisterClassW(&wc));
  HWND hwnd = CreateWindowW(kWindowClass, InstanceId().c_str(), WS_POPUP, 0, 0, 0, 0,
                            nullptr, nullptr, wc.hInstance, &tray);
  HANDLE ready = OpenEventW(EVENT_MODIFY_STATE, FALSE, EventName(parent).c_str());
  CHECK(hwnd && ready && SetEvent(ready));
  CloseHandle(ready);
  SetTimer(hwnd, 3, 10000, nullptr);
  MSG msg{};
  while (GetMessageW(&msg, nullptr, 0, 0) > 0) {
    CHECK(msg.message != WM_TIMER || msg.wParam != 3);
    DispatchMessageW(&msg);
  }
  return 0;
}
}  // namespace

int wmain(int argc, wchar_t** argv) {
  if (argc == 3 && !wcscmp(argv[1], L"--delayed-tray")) {
    return DelayedTray(wcstoul(argv[2], nullptr, 10));
  }
  if (argc == 3 && !wcscmp(argv[1], L"--reacquire")) {
    HANDLE ready = OpenEventW(EVENT_MODIFY_STATE, FALSE, EventName(wcstoul(argv[2], nullptr, 10)).c_str());
    HANDLE mutex = nullptr;
    CHECK(!AcquireOrForward(&mutex, 0) && !mutex);
    CHECK(ready && SetEvent(ready));
    CloseHandle(ready);
    CHECK(AcquireOrForward(&mutex) && mutex);
    CloseHandle(mutex);
    return 0;
  }
  if (argc == 3 && !wcscmp(argv[1], L"--wait-pid")) {
    HANDLE event = OpenEventW(EVENT_MODIFY_STATE, FALSE, EventName(wcstoul(argv[2], nullptr, 10)).c_str());
    CHECK(event && SetEvent(event));
    CloseHandle(event);
    return 0;
  }
  const bool missing = argc == 2 && !wcscmp(argv[1], L"--missing-tray");
  const bool release_only = argc == 2 && !wcscmp(argv[1], L"--release-only");
  CHECK(missing || release_only || ((argc == 2 || argc == 3) && !wcscmp(argv[1], L"--isolated-test")));
  wchar_t home[32768]{};
  CHECK(GetEnvironmentVariableW(L"USERPROFILE", home, ARRAYSIZE(home)));
  CHECK(Directory() + L"profile" == home);
  HANDLE host = nullptr;
  if (argc == 3) {
    host = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, FALSE, wcstoul(argv[2], nullptr, 10));
    DWORD size = ARRAYSIZE(home);
    CHECK(host && QueryFullProcessImageNameW(host, 0, home, &size));
    CHECK(Directory() + L"data\\node\\node.exe" == home);
  }
  if (!release_only) CHECK(!FindTray());
  CHECK(render_config::WaitPidArgument(0).empty());
  CHECK(render_config::WaitPidArgument(19) == L" --wait-pid 19");
  WNDCLASSW wc{};
  wc.hInstance = GetModuleHandleW(nullptr);
  wc.lpszClassName = L"FLUTTER_RUNNER_WIN32_WINDOW";
  wc.lpfnWndProc = TestWindow;
  CHECK(RegisterClassW(&wc));
  HWND ui = CreateWindowW(wc.lpszClassName, L"Test", WS_POPUP, 0, 0, 0, 0, nullptr, nullptr,
                          GetModuleHandleW(nullptr), nullptr);
  CHECK(ui && !OpenPeer(ui, L"dsh_go_tray.exe"));
  Menu menu{L"测试", false, {{"open", L"打开"}, {"pair", L"配对"}, {"quit", L"退出"}}, L"zh"};
  if (missing) {
    CHECK(!StartTray(ui, menu));
    std::puts("PASS: missing tray reports failure for built-in fallback");
    const auto fixture = Directory() + L"dsh_go_tray.exe";
    CHECK(CopyFileW((Directory() + L"dsh_go.exe").c_str(), fixture.c_str(), TRUE));
    HANDLE ready = CreateEventW(nullptr, TRUE, FALSE, EventName(GetCurrentProcessId()).c_str());
    HANDLE delayed = Launch((L"--delayed-tray " + std::to_wstring(GetCurrentProcessId())).c_str());
    CHECK(ready && delayed && WaitForSingleObject(ready, 3000) == WAIT_OBJECT_0);
    CloseHandle(ready);
    CHECK(Send(ui, Request::kRegister, &menu) == 1);
    Registration registration;
    registration.menu = menu;
    CHECK(registration.Release(ui) == "lost");
    CHECK(!registration.CancelRelease(ui) && registration.Pending());
    CHECK(!Send(ui, Request::kUpdate, &menu));
    CHECK(TakeAction(ui).empty());
    const Menu invalid{};
    CHECK(!Send(ui, Request::kRegister, &invalid) && !Send(ui, Request::kUpdate, &menu));
    CHECK(registration.Recover(ui) && !registration.Pending());
    MSG ready_action{};
    CHECK(PeekMessageW(&ready_action, ui, kActionReady, kActionReady, PM_REMOVE));
    CHECK(TakeAction(ui) == "quit");
    CHECK(Send(ui, Request::kUpdate, &menu));
    CHECK(Send(ui, Request::kQuitCancel) == 1);
    CHECK(Send(ui, Request::kQuitBegin) == 1);
    HANDLE resume = CreateEventW(nullptr, TRUE, FALSE, EventName(GetProcessId(delayed)).c_str());
    HWND peer = FindTray();
    CHECK(resume && peer && SendMessageW(peer, WM_APP + 1, 0, 0));
    CHECK(!QuitTray(ui));
    CHECK(!registration.CancelQuit(ui) && registration.pending_quit_cancel_);
    CHECK(SetEvent(resume));
    CloseHandle(resume);
    // A successful register cannot cancel a legitimate Quit or deliver Open.
    CHECK(Send(ui, Request::kRegister, &menu) == 1 && TakeAction(ui).empty());
    CHECK(!registration.Recover(ui) && registration.pending_quit_cancel_);
    CHECK(TakeAction(ui).empty());
    CHECK(registration.Recover(ui) && !registration.Pending());
    CHECK(TakeAction(ui) == "open" && TakeAction(ui).empty());
    MSG message{};
    while (PeekMessageW(&message, nullptr, 0, 0, PM_REMOVE)) DispatchMessageW(&message);
    CHECK(IsWindowVisible(ui));
    ShowWindow(ui, SW_HIDE);
    CHECK(registration.Release(ui) == "accepted" && registration.CancelRelease(ui));
    std::puts("PASS: stalled Quit and missed cancel require cancellation before recovery, one Open, then release");
    CHECK(QuitTray(ui) && Succeeded(delayed) && QuitTray(ui));
    CHECK(DeleteFileW(fixture.c_str()));
    DestroyWindow(ui);
    std::puts("PASS: delayed release, lost cancel, automatic re-registration and update");
    return 0;
  }
  if (release_only) {
    CHECK(StartTray(ui, menu) && Send(ui, Request::kUiReleasing));
    DestroyWindow(ui);
    return 0;
  }
  for (auto action : {"pair", "check_update", "toggle_render_mode"}) {
    const auto id = static_cast<wchar_t>(ActionId(action));
    wchar_t record[] = {L'1', L'e', L'n', 0, L'T', 0, id, 0, L'A', 0};
    COPYDATASTRUCT data{0, sizeof(record), record};
    Menu decoded;
    CHECK(DecodeMenu(data, &decoded));
    CHECK(decoded.auto_start && decoded.locale == L"en" && decoded.tooltip == L"T");
    CHECK(decoded.items.size() == 1 && decoded.items.front().key == action);
  }
  DWORD bytes = 0;
  CHECK(PayloadBytes(10, &bytes) && bytes == 20);
  CHECK(!PayloadBytes(SIZE_MAX, &bytes));
  CHECK(!PayloadBytes(MAXDWORD / sizeof(wchar_t) + 1ULL, &bytes));
  HANDLE mutex = nullptr;
  CHECK(AcquireOrForward(&mutex) && mutex);
  SetDiscoverable(ui, true);
  HANDLE forwarded = nullptr;
  CHECK(AcquireOrForward(&forwarded, 0) && !forwarded && IsWindowVisible(ui));
  SetDiscoverable(ui, false);
  ShowWindow(ui, SW_HIDE);
  HANDLE ready = CreateEventW(nullptr, TRUE, FALSE, EventName(GetCurrentProcessId()).c_str());
  HANDLE replacement = Launch((L"--reacquire " + std::to_wstring(GetCurrentProcessId())).c_str(), L"dsh_go.exe");
  CHECK(ready && replacement && WaitForSingleObject(ready, 3000) == WAIT_OBJECT_0);
  static_assert(kAcquireMs >= 85000 && kAcquireMs > kUiQuitMs);
  CHECK(!render_config::WaitForProcessExit(GetProcessId(replacement), 12500));
  CloseHandle(mutex);
  CHECK(render_config::WaitForProcessExit(GetProcessId(replacement), 4000) && Succeeded(replacement));
  CloseHandle(ready);
  std::puts("PASS: live forward, held mutex, withdrawn HWND, timeout and replacement acquisition");
  COPYDATASTRUCT invalid{};
  CHECK(!DecodeMenu(invalid, &menu));
  CHECK(StartTray(ui, menu));
  HWND tray = FindTray();
  CHECK(tray && !IsWindowVisible(tray) && !GetParent(tray));
  auto peer = OpenPeer(tray, L"dsh_go_tray.exe");
  CHECK(peer && Succeeded(Launch(L"")) && tray == FindTray());
  CHECK(!Send(ui, Request::kStopTray));
  HWND impostor = CreateWindowW(L"STATIC", nullptr, WS_POPUP, 0, 0, 0, 0, nullptr, nullptr,
                                GetModuleHandleW(nullptr), nullptr);
  wchar_t truncated[] = {L'0', 0, L'T', 0, 1, 0, L'x'};
  COPYDATASTRUCT bad{static_cast<ULONG_PTR>(Request::kRegister), sizeof(truncated), truncated};
  CHECK(impostor && !SendMessageW(tray, WM_COPYDATA, reinterpret_cast<WPARAM>(impostor),
                                  reinterpret_cast<LPARAM>(&bad)));
  CHECK(!Send(impostor, Request::kUpdate, &menu) && Send(ui, Request::kUpdate, &menu));
  CHECK(!QuitTray(impostor) && FindTray() == tray);
  DestroyWindow(impostor);
  CHECK(Send(ui, Request::kUiReleasing) && Send(ui, Request::kUiReleaseConfirm));
  CHECK(Send(ui, Request::kUiReleaseCancel) && Send(ui, Request::kUpdate, &menu));
  std::puts("PASS: checked framing, malformed registration preserves owner, release rollback");
  NOTIFYICONDATAW icon{sizeof(icon)};
  icon.hWnd = tray;
  icon.uID = 1;
  CHECK(Shell_NotifyIconW(NIM_DELETE, &icon));
  SendMessageW(tray, RegisterWindowMessageW(L"TaskbarCreated"), 0, 0);
  menu.locale = L"en";
  menu.auto_start = true;
  menu.items[1].label = L"Pair a phone";
  CHECK(Send(ui, Request::kUpdate, &menu));
  // Exercise hot restore without real mouse input or an Explorer restart.
  SendMessageW(tray, WindowsTray::kCallbackMessage, 0, WM_LBUTTONUP);
  Registration registration;
  CHECK(registration.Release(ui) == "refused" && !registration.Pending());
  CHECK(TakeAction(ui) == "open");
  MSG msg{};
  while (PeekMessageW(&msg, nullptr, 0, 0, PM_REMOVE)) DispatchMessageW(&msg);
  CHECK(IsWindowVisible(ui));
  CHECK(!Send(ui, Request::kUiReleasing));
  ShowWindow(ui, SW_HIDE);
  HANDLE helper = Launch(L"--stop-tray");
  CHECK(helper);
  const auto until = GetTickCount64() + 3000;
  while (!PeekMessageW(&msg, ui, kActionReady, kActionReady, PM_REMOVE)) {
    CHECK(GetTickCount64() < until);
    MsgWaitForMultipleObjects(0, nullptr, FALSE, 100, QS_POSTMESSAGE);
  }
  CHECK(TakeAction(ui) == "quit");
  HANDLE reopen = CreateEventW(nullptr, TRUE, FALSE, EventName(GetProcessId(peer)).c_str());
  CHECK(reopen);
  SendMessageW(tray, WindowsTray::kCallbackMessage, 0, WM_LBUTTONUP);
  SendMessageW(tray, WindowsTray::kCallbackMessage, 0, WM_LBUTTONUP);
  CHECK(Send(ui, Request::kQuit));
  CHECK(Succeeded(peer) && Succeeded(helper));
  CHECK(WaitForSingleObject(reopen, 4000) == WAIT_OBJECT_0);
  CloseHandle(reopen);
  std::puts("PASS: tray open during quit survives shutdown");
  CHECK(!FindTray());
  CHECK(StartTray(ui, menu));
  tray = FindTray();
  peer = OpenPeer(tray, L"dsh_go_tray.exe");
  CHECK(peer && Send(ui, Request::kUiReleasing));
  CHECK(!Send(ui, Request::kUpdate, &menu));
  HANDLE event = CreateEventW(nullptr, TRUE, FALSE, EventName(GetCurrentProcessId()).c_str());
  CHECK(event);
  SendMessageW(tray, WindowsTray::kCallbackMessage, 0, WM_LBUTTONUP);
  CHECK(WaitForSingleObject(event, 4000) == WAIT_OBJECT_0);
  CloseHandle(event);
  DestroyWindow(ui);
  CHECK(Succeeded(Launch(L"--release-only", L"dsh_go.exe")));
  CHECK(tray == FindTray());
  if (host) CHECK(WaitForSingleObject(host, 0) == WAIT_TIMEOUT && !HostStopped());
  CHECK(Succeeded(Launch(L"--stop-tray")));
  if (host) {
    CHECK(WaitForSingleObject(host, 2000) == WAIT_OBJECT_0);
    CloseHandle(host);
    std::puts("PASS: original Host process survived release and exited on cold quit");
  }
  CHECK(Succeeded(peer) && !FindTray() && HostStopped());
  CHECK(!Send(nullptr, Request::kUiReleasing));
  // A nonzero CLI exit must fail the helper, not take the icon down. Only
  // this isolated child inherits the invalid Node option.
  HWND retry = CreateWindowW(wc.lpszClassName, nullptr, WS_POPUP, 0, 0, 0, 0, nullptr, nullptr, wc.hInstance, nullptr);
  const DWORD length = GetEnvironmentVariableW(L"NODE_OPTIONS", nullptr, 0);
  std::wstring options(length, L'\0');
  if (length) GetEnvironmentVariableW(L"NODE_OPTIONS", options.data(), length);
  CHECK(SetEnvironmentVariableW(L"NODE_OPTIONS", L"--invalid-test-option"));
  CHECK(retry && StartTray(retry, menu));
  CHECK(SetEnvironmentVariableW(L"NODE_OPTIONS", length ? options.c_str() : nullptr));
  tray = FindTray();
  peer = OpenPeer(tray, L"dsh_go_tray.exe");
  CHECK(peer && Send(retry, Request::kUiReleasing));
  DestroyWindow(retry);
  helper = Launch(L"--stop-tray");
  DWORD failed = 0;
  CHECK(helper && WaitForSingleObject(helper, 5000) == WAIT_OBJECT_0);
  CHECK(GetExitCodeProcess(helper, &failed) && failed != 0 && FindTray() == tray);
  CloseHandle(helper);
  retry = CreateWindowW(wc.lpszClassName, nullptr, WS_POPUP, 0, 0, 0, 0, nullptr, nullptr, wc.hInstance, nullptr);
  CHECK(retry && StartTray(retry, menu) && Send(retry, Request::kQuit) && Succeeded(peer));
  DestroyWindow(retry);
  std::puts("PASS: failed CLI returns nonzero, same tray survives and accepts a new UI");
  std::puts("PASS: isolated tray IPC, singleton, hot restore, release, --wait-pid, UI and cold quit");
  return 0;
}
