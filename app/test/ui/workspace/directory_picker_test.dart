import 'dart:async';
import 'dart:io';

import 'package:dsh_app/desktop/platform.dart';
import 'package:dsh_app/l10n/l10n.dart';
import 'package:dsh_app/state/agent_backend_state.dart';
import 'package:dsh_app/state/agent_settings_state.dart';
import 'package:dsh_app/state/connection_state.dart';
import 'package:dsh_app/state/hosts_state.dart';
import 'package:dsh_app/ui/chat/agent/agent_empty_state.dart';
import 'package:dsh_app/ui/workspace/directory_picker.dart';
import 'package:dsh_app/ui/workspace/workspace_actions.dart';
import 'package:dsh_app/ui/workspace/workspace_switcher.dart';
import 'package:dsh_client/dsh_client.dart';
import 'package:flutter/material.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:shared_preferences/shared_preferences.dart';

import '../../shell/golden_harness.dart';
import '../../workspace/support.dart';

class _Drives extends FakeWorkspaceHost {
  final listed = <String?>[];
  Completer<void>? gate;

  Future<DirectoryLevel> read(String? path) async {
    listed.add(path);
    await gate?.future;
    const root = DirectoryEntry(name: 'E:', path: r'E:\');
    const child = DirectoryEntry(name: 'Some_Good_Project', path: r'E:\Some_Good_Project');
    final atRoot = path == root.path;
    return DirectoryLevel(
      path: path!,
      home: r'C:\Users\fixture',
      crumbs: [root, if (!atRoot) child],
      entries: [if (atRoot) child],
    );
  }
}

Future<void> _settle(WidgetTester tester) async {
  await tester.pump();
  await tester.pump(const Duration(milliseconds: 450));
  await tester.pump(const Duration(milliseconds: 450));
}

void main() {
  late _Drives host;
  String? result;
  String? dialog;
  setUp(() {
    SharedPreferences.setMockInitialValues({});
    debugDesktop = true;
    host = _Drives();
    result = dialog = null;
  });
  tearDown(() => debugDesktop = null);

  Future<void> open(
    WidgetTester tester, {
    String? pick,
    bool remote = false,
    bool agent = false,
    bool add = false,
  }) async {
    final client = DshClient.withCarrier(host);
    addTearDown(client.close);
    final connection = HostConnection(
      client: client,
      isLocal: false,
      hasDsh: remote,
      kind: HostKind.computer,
      hostId: remote ? 'paired' : HostRef.thisComputer.id,
    );
    await tester.pumpWidget(
      goldenApp(
        brightness: Brightness.light,
        overrides: [
          ...workspaceOverrides(host, connection: connection),
          defaultHostProvider.overrideWithValue(remote ? const HostRef.computer('paired') : HostRef.thisComputer),
          agentChatControlsProvider.overrideWithValue((view: AgentChatView(backendId: 'codex'), unknown: false)),
          localDirectoryReaderProvider.overrideWithValue(host.read),
          localDrivesProvider.overrideWith((ref) async => [r'C:\', r'E:\']),
        ],
        home: Scaffold(
          body: agent
              ? AgentEmptyState(backendId: 'codex', label: 'Codex', opening: false, onSuggestion: (_) {})
              : Builder(
                  builder: (context) => TextButton(
                    onPressed: () async {
                      if (add) {
                        result = (await addWorkspace(context))?.path;
                        return;
                      }
                      result = await showDirectoryPicker(
                        context,
                        title: '添加工作区',
                        chooseDirectory: (title) async {
                          dialog = title;
                          return pick;
                        },
                      );
                    },
                    child: const Text('Open'),
                  ),
                ),
        ),
      ),
    );
    await _settle(tester);
    await tester.tap(find.text(agent ? appL10n.viewEmptyHostDefaultDirectory : 'Open'));
    await _settle(tester);
  }

  test('Windows enumerates fixed drive roots once in stable order', () async {
    final container = ProviderContainer();
    addTearDown(container.dispose);
    final drives = await container.read(localDrivesProvider.future);
    expect(drives, isNotEmpty);
    expect(drives, drives.toSet().toList()..sort());
    expect(drives, everyElement(matches(RegExp(r'^[A-Z]:\\$'))));
  }, skip: !Platform.isWindows);

  testWidgets('native choice returns the original path directly', (tester) async {
    await open(tester, pick: r'E:\项目\demo');
    await tester.tap(find.text(appL10n.remoteDirectoryPickerTitle));
    await _settle(tester);
    expect(dialog, '添加工作区');
    expect(result, r'E:\项目\demo');
    expect(host.argsOf('directoryPicker/list'), isEmpty);
  });

  testWidgets('cancelling native chooser leaves locations open', (tester) async {
    await open(tester);
    await tester.tap(find.text(appL10n.remoteDirectoryPickerTitle));
    await _settle(tester);
    expect(dialog, '添加工作区');
    expect(result, isNull);
    expect(find.text('主目录'), findsOneWidget);
    expect(tester.takeException(), isNull);
  });

  testWidgets('drive to subfolder, parent drive, then locations', (tester) async {
    await open(tester);
    expect(find.text(r'C:\'), findsOneWidget);
    await tester.tap(find.text(r'E:\'));
    await _settle(tester);
    await tester.tap(find.text('Some_Good_Project'));
    await _settle(tester);
    await tester.binding.handlePopRoute();
    await _settle(tester);
    expect(host.argsOf('directoryPicker/list'), isEmpty);
    expect(host.listed, [r'E:\', r'E:\Some_Good_Project', r'E:\']);
    await tester.binding.handlePopRoute();
    await _settle(tester);
    expect(find.text('主目录'), findsOneWidget);
    expect(find.text(r'E:\'), findsOneWidget);
  });

  test('desktop directory reader lists actual folders but not files', () async {
    final c = ProviderContainer();
    addTearDown(c.dispose);
    final dir = Directory.current;
    final level = await c.read(localDirectoryReaderProvider)(dir.path);
    expect(level.crumbs.last.path, dir.path);
    expect(level.entries.map((e) => e.name), containsAll(['lib', 'test']));
    expect(level.entries.map((e) => e.name), isNot(contains('pubspec.yaml')));
  });

  testWidgets('an agents-only workspace switcher opens Add before any DSH RPC', (tester) async {
    final client = DshClient.withCarrier(host);
    addTearDown(client.close);
    final conn = HostConnection(
      client: client,
      isLocal: false,
      hasDsh: false,
      kind: HostKind.computer,
      hostId: HostRef.thisComputer.id,
    );
    await tester.pumpWidget(
      goldenApp(
        brightness: Brightness.light,
        overrides: [
          ...workspaceOverrides(host, connection: conn),
          defaultHostProvider.overrideWithValue(HostRef.thisComputer),
          localDrivesProvider.overrideWith((ref) async => []),
        ],
        home: Scaffold(body: WorkspaceSwitcher(onManage: () {})),
      ),
    );
    await _settle(tester);
    await tester.tap(find.text(appL10n.remoteWorkspaceAllChats));
    await _settle(tester);
    await tester.tap(find.text(appL10n.remoteWorkspaceAdd));
    await _settle(tester);
    expect(find.text(appL10n.remoteDirectoryPickerTitle), findsOneWidget);
    expect(host.argsOf('workspace/create'), isEmpty);
    expect(host.argsOf('directoryPicker/list'), isEmpty);
  });

  testWidgets('Codex can use a local folder directly without Web or workspace RPC', (tester) async {
    await open(tester, agent: true);
    await tester.tap(find.text(r'E:\'));
    await _settle(tester);
    await tester.tap(find.text('Some_Good_Project'));
    await _settle(tester);
    await tester.tap(find.byType(FilledButton).last);
    await _settle(tester);
    final c = ProviderScope.containerOf(tester.element(find.byType(AgentEmptyState)));
    expect(c.read(agentNewChatCwdProvider), r'E:\Some_Good_Project');
    expect(host.argsOf('directoryPicker/list'), isEmpty);
    expect(host.argsOf('workspace/create'), isEmpty);
    c.read(activeHostProvider.notifier).select(const HostRef.computer('other'));
    expect(c.read(agentFolderProvider), isNull);
  });

  for (final pending in [true, false]) {
    testWidgets('switching host revokes listing and confirmation (pending: $pending)', (tester) async {
      if (pending) host.gate = Completer<void>();
      await open(tester, add: true);
      await tester.tap(find.text(r'E:\'));
      await _settle(tester);
      expect(host.listed, [r'E:\']);
      if (!pending) expect(find.text('Some_Good_Project'), findsOneWidget);
      final c = ProviderScope.containerOf(tester.element(find.byType(DirectoryBrowserPage)));
      c.read(activeHostProvider.notifier).select(const HostRef.computer('other'));
      host.gate?.complete();
      await _settle(tester);
      expect(find.text('Some_Good_Project'), findsNothing);
      expect(find.text(r'E:\'), findsNothing);
      expect(find.byType(FilledButton), findsNothing);
      await tester.binding.handlePopRoute();
      await _settle(tester);
      expect(find.text(r'E:\'), findsNothing);
      expect(host.argsOf('workspace/create'), isEmpty);
      expect(result, isNull);
    });
  }

  testWidgets('paired computer never offers local paths', (tester) async {
    await open(tester, remote: true);
    expect(find.text('主目录'), findsOneWidget);
    expect(find.text(appL10n.remoteDirectoryPickerTitle), findsNothing);
    expect(find.text(r'E:\'), findsNothing);
  });
}
