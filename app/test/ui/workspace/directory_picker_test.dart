import 'dart:async';
import 'dart:io';

import 'package:dsh_app/desktop/platform.dart';
import 'package:dsh_app/l10n/l10n.dart';
import 'package:dsh_app/remote/computer/computer_link.dart';
import 'package:dsh_app/state/agent_backend_state.dart';
import 'package:dsh_app/state/agent_settings_state.dart';
import 'package:dsh_app/state/connection_state.dart';
import 'package:dsh_app/state/hosts_state.dart';
import 'package:dsh_app/state/settings_state.dart';
import 'package:dsh_app/state/workspaces_state.dart';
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

class _Link extends Fake implements ComputerLink {
  _Link(this.currentClient, this.dsh);
  final DshClient dsh;
  final updates = StreamController<DshClient>.broadcast();
  final gate = Completer<void>();
  int starts = 0;

  @override
  DshClient currentClient;
  @override
  bool get hasDsh => currentClient == dsh;
  @override
  Stream<DshClient> get clients => updates.stream;
  @override
  Stream<HostLinkStatus> get statuses => const Stream.empty();
  @override
  HostLinkStatus get status => const HostLinkStatus(HostLinkPhase.connected);
  @override
  Future<DshClient> open() async => currentClient;
  @override
  Future<void> useDsh({bool install = false}) async {
    starts++;
    await gate.future;
    updates.add(currentClient = dsh);
  }
}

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
  late HostConnection connection;
  String? result;
  String? dialog;
  setUp(() {
    SharedPreferences.setMockInitialValues({});
    debugDesktop = true;
    host = _Drives();
    result = dialog = null;
  });
  tearDown(() => debugDesktop = null);

  test('changing host while useDsh is pending prevents workspace registration', () async {
    const path = r'E:\Some_Good_Project';
    final dsh = FakeWorkspaceHost(folders: [path]);
    final client = DshClient.withCarrier(host);
    final link = _Link(client, DshClient.withCarrier(dsh));
    addTearDown(client.close);
    addTearDown(link.dsh.close);
    addTearDown(link.updates.close);
    final container = ProviderContainer(
      overrides: [
        defaultHostProvider.overrideWithValue(HostRef.thisComputer),
        hostLinkProvider(HostRef.thisComputer).overrideWithValue(link),
        settingsProvider.overrideWith(() => FakeSettings(const AppSettings(loaded: true))),
      ],
    );
    addTearDown(container.dispose);
    container.listen(workspacesProvider, (_, _) {});
    await container.read(remoteConnectionProvider(HostRef.thisComputer).future);
    final add = container.read(workspacesProvider.notifier).add(path);
    expect(link.starts, 1);
    container.read(activeHostProvider.notifier).select(const HostRef.computer('other'));
    link.gate.complete();
    await expectLater(add, throwsA(isA<DshTransportException>()));
    expect(dsh.argsOf('workspace/create'), isEmpty);
    expect(host.argsOf('workspace/create'), isEmpty);
  });

  Future<void> open(
    WidgetTester tester, {
    FutureOr<String?> pick,
    bool remote = false,
    bool agent = false,
    bool add = false,
  }) async {
    final client = DshClient.withCarrier(host);
    addTearDown(client.close);
    connection = HostConnection(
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
          activeConnectionProvider.overrideWith((ref) => AsyncData(connection)),
          if (agent) agentBackendChoiceProvider.overrideWithBuild((_, _) => 'codex'),
          if (agent && !remote) thisHostAgentsConnectionProvider.overrideWithValue(connection),
          settingsProvider.overrideWith(() => FakeSettings(const AppSettings(loaded: true))),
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
    await tester.tap(find.text(appL10n.remoteDirectoryChooseInFileManager));
    await _settle(tester);
    expect(dialog, '添加工作区');
    expect(result, r'E:\项目\demo');
    expect(host.argsOf('directoryPicker/list'), isEmpty);
  });

  testWidgets('cancelling native chooser leaves locations open', (tester) async {
    await open(tester);
    await tester.tap(find.text(appL10n.remoteDirectoryChooseInFileManager));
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

  testWidgets('a typed Windows folder still goes up to the drive before leaving', (tester) async {
    await open(tester);
    await tester.tap(find.text(appL10n.remoteDirectoryEnterPath));
    await _settle(tester);
    await tester.enterText(find.byType(TextField), r'E:\Some_Good_Project');
    await tester.tap(find.text(appL10n.remoteDirectoryGo));
    await _settle(tester);
    await tester.tap(find.byTooltip('返回'));
    await _settle(tester);
    expect(host.listed, [r'E:\Some_Good_Project', r'E:\']);
    await tester.tap(find.byTooltip('返回'));
    await _settle(tester);
    expect(find.text(appL10n.remoteDirectoryChooseInFileManager), findsOneWidget);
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

  testWidgets('the switcher starts DSH only on confirmation and selects the new workspace', (tester) async {
    const path = r'E:\Some_Good_Project';
    final dsh = FakeWorkspaceHost(folders: [path]);
    final client = DshClient.withCarrier(host);
    final link = _Link(client, DshClient.withCarrier(dsh));
    addTearDown(client.close);
    addTearDown(link.dsh.close);
    addTearDown(link.updates.close);
    await tester.pumpWidget(
      goldenApp(
        brightness: Brightness.light,
        overrides: [
          defaultHostProvider.overrideWithValue(HostRef.thisComputer),
          hostLinkProvider(HostRef.thisComputer).overrideWithValue(link),
          settingsProvider.overrideWith(() => FakeSettings(const AppSettings(loaded: true))),
          localDirectoryReaderProvider.overrideWithValue(host.read),
          localDrivesProvider.overrideWith((ref) async => [r'E:\']),
        ],
        home: Scaffold(body: WorkspaceSwitcher(onManage: () {})),
      ),
    );
    await _settle(tester);
    await tester.tap(find.text(appL10n.remoteWorkspaceAllChats));
    await _settle(tester);
    await tester.tap(find.text(appL10n.remoteWorkspaceAdd));
    await _settle(tester);
    expect(find.text(appL10n.remoteDirectoryChooseInFileManager), findsOneWidget);
    await tester.tap(find.text(r'E:\'));
    await _settle(tester);
    await tester.tap(find.text('Some_Good_Project'));
    await _settle(tester);
    expect(link.starts, 0);
    await tester.tap(find.byType(FilledButton).last);
    await _settle(tester);
    expect(link.starts, 1);
    expect(host.argsOf('workspace/create'), isEmpty);
    expect(host.argsOf('directoryPicker/list'), isEmpty);
    link.gate.complete();
    await _settle(tester);
    final c = ProviderScope.containerOf(tester.element(find.byType(WorkspaceSwitcher)));
    expect(c.read(selectedWorkspaceProvider)?.path, path);
    expect(dsh.argsOf('workspace/create'), hasLength(1));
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
    expect(c.exists(activeConnectionProvider), isFalse);
    expect(c.read(agentNewChatCwdProvider), r'E:\Some_Good_Project');
    expect(host.argsOf('directoryPicker/list'), isEmpty);
    expect(host.argsOf('workspace/create'), isEmpty);
    c.read(activeHostProvider.notifier).select(const HostRef.computer('other'));
    expect(c.read(agentFolderProvider), isNull);
  });

  testWidgets('a paired agent uses its host directory without registering a workspace', (tester) async {
    await open(tester, remote: true, agent: true);
    expect(find.text(appL10n.remoteDirectoryChooseInFileManager), findsNothing);
    expect(find.text(r'E:\'), findsNothing);
    await tester.tap(find.text(appL10n.remoteDirectoryHome));
    await _settle(tester);
    await tester.tap(find.byType(FilledButton).last);
    await _settle(tester);
    final c = ProviderScope.containerOf(tester.element(find.byType(AgentEmptyState)));
    expect(c.read(agentNewChatCwdProvider), host.home);
    expect(host.listed, isEmpty);
    expect(host.argsOf('workspace/create'), isEmpty);
  });

  testWidgets('a stale route result cannot submit a path to the next host', (tester) async {
    await open(tester, add: true);
    final context = tester.element(find.byType(DirectoryLocationsSheet));
    final container = ProviderScope.containerOf(context);
    final remote = FakeWorkspaceHost(folders: [r'E:\local']);
    final client = DshClient.withCarrier(remote);
    addTearDown(client.close);
    Navigator.of(context).pop(r'E:\local');
    connection = HostConnection(client: client, isLocal: false, kind: HostKind.computer, hostId: 'paired');
    container.read(activeHostProvider.notifier).select(const HostRef.computer('paired'));
    container.invalidate(activeConnectionProvider);
    await _settle(tester);
    expect(remote.argsOf('workspace/create'), isEmpty);
    expect(result, isNull);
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

  testWidgets('native result is ignored when the host changes during the dialog', (tester) async {
    final pending = Completer<String?>();
    await open(tester, pick: pending.future);
    await tester.tap(find.text(appL10n.remoteDirectoryChooseInFileManager));
    final c = ProviderScope.containerOf(tester.element(find.byType(DirectoryLocationsSheet)));
    c.read(activeHostProvider.notifier).select(const HostRef.computer('other'));
    pending.complete(r'E:\local');
    await _settle(tester);
    expect(dialog, '添加工作区');
    expect(result, isNull);
    expect(find.text(appL10n.remoteDirectoryChooseInFileManager), findsNothing);
  });

  testWidgets('replacing the client on the same host revokes the selection', (tester) async {
    await open(tester, add: true);
    await tester.tap(find.text(r'E:\'));
    await _settle(tester);
    final c = ProviderScope.containerOf(tester.element(find.byType(DirectoryBrowserPage)));
    final replacement = DshClient.withCarrier(host);
    addTearDown(replacement.close);
    connection = HostConnection(
      client: replacement,
      isLocal: false,
      kind: HostKind.computer,
      hostId: HostRef.thisComputer.id,
    );
    c.invalidate(activeConnectionProvider);
    await _settle(tester);
    expect(find.byType(FilledButton), findsNothing);
    expect(host.argsOf('workspace/create'), isEmpty);
  });

  testWidgets('paired computer never offers local paths', (tester) async {
    await open(tester, remote: true);
    expect(find.text('主目录'), findsOneWidget);
    expect(find.text(appL10n.remoteDirectoryChooseInFileManager), findsNothing);
    expect(find.text(r'E:\'), findsNothing);
    await tester.tap(find.text('主目录'));
    await _settle(tester);
    expect(host.listed, isEmpty);
    expect(host.argsOf('directoryPicker/list'), hasLength(1));
  });
}
