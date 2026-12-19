// Standalone unit test for Windows firewall elevation path validation, Win32
// CommandLineToArgvW quoting, and netsh command construction. Never mutates
// host firewall rules or invokes UAC.
//
// Compile & run (x64 Native Tools / vcvars64.bat):
//   cl /std:c++17 /W4 /WX /wd4100 /EHsc /utf-8 /DUNICODE /D_UNICODE /DNOMINMAX
//      /D_HAS_EXCEPTIONS=0 firewall_elevation.cpp firewall_elevation_test.cpp
//      shell32.lib ole32.lib /Fe:firewall_elevation_test.exe
//   .\firewall_elevation_test.exe

#include "firewall_elevation.h"

#include <shellapi.h>

#include <cstdio>
#include <cstdlib>
#include <fstream>
#include <string>
#include <vector>

namespace {

int g_failures = 0;

void Check(bool cond, const char* expr, int line) {
  if (!cond) {
    std::fprintf(stderr, "FAIL line %d: %s\n", line, expr);
    ++g_failures;
  }
}

#define CHECK(expr) Check((expr), #expr, __LINE__)

std::vector<std::wstring> ParseCommandLine(const std::wstring& cmdline) {
  int argc = 0;
  wchar_t** argv = ::CommandLineToArgvW(cmdline.c_str(), &argc);
  std::vector<std::wstring> args;
  if (argv != nullptr) {
    for (int i = 0; i < argc; ++i) {
      args.emplace_back(argv[i]);
    }
    ::LocalFree(argv);
  }
  return args;
}

void TestValidateHostProgramPath() {
  const std::wstring exe = L"D:\\Apps\\DSH Go\\dsh_go.exe";
  auto node = firewall::ValidateHostProgramPath(
      L"D:/Apps/DSH Go/data/node/NODE.EXE", exe);
  CHECK(node.ok);
  CHECK(node.normalized == L"D:\\Apps\\DSH Go\\data\\node\\node.exe");
  auto rust = firewall::ValidateHostProgramPath(
      L"D:\\Apps\\DSH Go\\data\\host\\dsh-agent-host.exe", exe);
  CHECK(rust.ok);
  CHECK(rust.normalized == L"D:\\Apps\\DSH Go\\data\\host\\dsh-agent-host.exe");
  const std::wstring tricky = L"C:\\Users\\\u5F20\u4E09\\My & (App) '1' [2026]";
  CHECK(firewall::ValidateHostProgramPath(tricky + L"\\data\\node\\node.exe",
                                          tricky + L"\\dsh_go.exe").ok);

  const wchar_t* bad_paths[] = {
      L"D:\\Elsewhere\\data\\host\\dsh-agent-host.exe",
      L"D:\\Elsewhere\\data\\node\\node.exe",
      L"D:\\Apps\\DSH Go\\data\\host\\node.exe",
      L"D:\\Apps\\DSH Go\\data\\node\\dsh-agent-host.exe",
      L"D:\\Apps\\DSH Go\\data\\node\\..\\host\\dsh-agent-host.exe",
      L"D:\\Apps\\DSH Go\\data\\host\\dsh-agent-host.exe:stream",
      L"",
      L"   ",
      L" C:\\data\\node\\node.exe",
      L"C:\\data\\node\\node.exe ",
      L"data\\node\\node.exe",
      L"C:node.exe",
      L"\\\\evil\\share\\node.exe",
      L"\\\\?\\C:\\data\\node\\node.exe",
      L"C:\\Windows\\System32\\cmd.exe",
      L"C:\\data\\node\\node.exe.bat",
      L"C:\\data\\node\\notnode.exe",
      L"C:\\a\"b\\node.exe",
      L"C:\\a\r\nb\\node.exe",
      L"C:\\a\tb\\node.exe",
      L"C:\\a|b\\node.exe",
      L"C:\\a<b\\node.exe",
      L"C:\\a>b\\node.exe",
      L"C:\\a*b\\node.exe",
      L"C:\\a?b\\node.exe",
      L"C:\\data\\node\\node.exe:stream",
      L"C:\\data\\..\\Windows\\System32\\cmd.exe",
  };
  for (const wchar_t* bad : bad_paths) {
    auto r = firewall::ValidateHostProgramPath(bad, exe);
    CHECK(!r.ok);
    CHECK(r.error_code == "invalid_program");
  }
}

void TestDefaultBundledNodePath() {
  CHECK(firewall::DefaultBundledNodePath(L"D:\\DSH Go\\dsh_go.exe") ==
        L"D:\\DSH Go\\data\\node\\node.exe");
  CHECK(firewall::DefaultBundledNodePath(L"D:/DSH Go/dsh_go.exe") ==
        L"D:\\DSH Go\\data\\node\\node.exe");
  CHECK(firewall::DefaultBundledNodePath(L"dsh_go.exe").empty());
}

void TestQuoteWin32ArgRoundTrip() {
  const std::wstring samples[] = {
      L"plain",
      L"C:\\Program Files\\DSH Go\\data\\node\\node.exe",
      L"C:\\Users\\\u5F20\u4E09\\DSH & Go (1) 'x'\\node.exe",
      L"arg with \"quotes\" and \\trailing\\",
      L"a\\\\\"b",
      L"",
  };
  for (const auto& s : samples) {
    std::wstring cmdline = L"prog.exe " + firewall::QuoteWin32Arg(s);
    auto argv = ParseCommandLine(cmdline);
    CHECK(argv.size() == 2);
    if (argv.size() == 2) {
      CHECK(argv[1] == s);
    }
  }
}

void TestHelperParamsAndNetshCommands() {
  const std::wstring program =
      L"C:\\Users\\\u5F20\u4E09\\DSH Go (Portable) & '1' [x]\\data\\node\\node.exe";
  const std::wstring netsh = L"C:\\Windows\\System32\\netsh.exe";

  // Helper parameters round-trip cleanly through CommandLineToArgvW.
  {
    std::wstring params = firewall::BuildHelperParameters(program);
    auto argv = ParseCommandLine(L"\"C:\\DSH Go\\dsh_go.exe\" " + params);
    CHECK(argv.size() == 3);
    if (argv.size() == 3) {
      CHECK(argv[1] == firewall::kHelperFlag);
      CHECK(argv[2] == program);
    }
  }

  // Exact three netsh commands round-trip cleanly with Private-only rule.
  auto cmds = firewall::BuildNetshCommandLines(netsh, program);
  CHECK(cmds.size() == 3);
  if (cmds.size() == 3) {
    // 1. Delete all inbound rules for this node.exe (removes Windows auto-block).
    auto a0 = ParseCommandLine(cmds[0]);
    CHECK(a0.size() == 8);
    if (a0.size() == 8) {
      CHECK(a0[0] == netsh);
      CHECK(a0[1] == L"advfirewall");
      CHECK(a0[2] == L"firewall");
      CHECK(a0[3] == L"delete");
      CHECK(a0[4] == L"rule");
      CHECK(a0[5] == L"name=all");
      CHECK(a0[6] == L"dir=in");
      CHECK(a0[7] == L"program=" + program);
    }

    // 2. Delete stale "DSH Go 主机" inbound rule from any previous install path.
    auto a1 = ParseCommandLine(cmds[1]);
    CHECK(a1.size() == 7);
    if (a1.size() == 7) {
      CHECK(a1[5] == std::wstring(L"name=") + firewall::kRuleName);
      CHECK(a1[6] == L"dir=in");
    }

    // 3. Add Private-only inbound allow rule for this node.exe.
    auto a2 = ParseCommandLine(cmds[2]);
    CHECK(a2.size() == 11);
    if (a2.size() == 11) {
      CHECK(a2[0] == netsh);
      CHECK(a2[1] == L"advfirewall");
      CHECK(a2[2] == L"firewall");
      CHECK(a2[3] == L"add");
      CHECK(a2[4] == L"rule");
      CHECK(a2[5] == std::wstring(L"name=") + firewall::kRuleName);
      CHECK(a2[6] == L"dir=in");
      CHECK(a2[7] == L"action=allow");
      CHECK(a2[8] == L"program=" + program);
      CHECK(a2[9] == L"profile=private");
      CHECK(a2[10] == L"enable=yes");
    }
  }
}

void TestIsRegularFile() {
  wchar_t temp_dir[MAX_PATH] = L"";
  DWORD len = ::GetTempPathW(MAX_PATH, temp_dir);
  CHECK(len > 0 && len < MAX_PATH);
  CHECK(!firewall::IsRegularFile(temp_dir));

  wchar_t temp_file[MAX_PATH] = L"";
  UINT created = ::GetTempFileNameW(temp_dir, L"dfw", 0, temp_file);
  CHECK(created != 0);
  if (created != 0) {
    CHECK(firewall::IsRegularFile(temp_file));
    ::DeleteFileW(temp_file);
    CHECK(!firewall::IsRegularFile(temp_file));
  }
}

}  // namespace

int main() {
  TestValidateHostProgramPath();
  TestDefaultBundledNodePath();
  TestQuoteWin32ArgRoundTrip();
  TestHelperParamsAndNetshCommands();
  TestIsRegularFile();

  if (g_failures > 0) {
    std::fprintf(stderr, "FAILED: %d assertions\n", g_failures);
    return EXIT_FAILURE;
  }
  std::printf("PASS: firewall_elevation_test\n");
  return EXIT_SUCCESS;
}
