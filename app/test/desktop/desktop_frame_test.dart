// The desktop window's behaviour: its keys, the pages that open beside the sidebar, the
// sidebar folding and resizing, a right click standing in for a long press, and a phone
// taking the pairing code.

import 'dart:async';
import 'dart:convert';

import 'package:dsh_app/desktop/dsh_presence.dart';
import 'package:dsh_app/desktop/this_computer.dart';
import 'package:dsh_app/desktop/ui/desktop_layout_state.dart';
import 'package:dsh_app/desktop/ui/desktop_sidebar.dart';
import 'package:dsh_app/desktop/ui/first_run.dart';
import 'package:dsh_app/l10n/l10n.dart';
import 'package:dsh_app/remote/computer/computer_link.dart';
import 'package:dsh_app/remote/computer/computer_road.dart';
import 'package:dsh_app/state/agent_backend_state.dart';
import 'package:dsh_app/state/chat_state.dart';
import 'package:dsh_app/state/connection_state.dart';
import 'package:dsh_app/state/hosts_state.dart';
import 'package:dsh_app/state/phone_state.dart' show phoneChannelProvider;
import 'package:dsh_app/state/sessions_state.dart';
import 'package:dsh_app/state/settings_state.dart';
import 'package:dsh_app/ui/chat/chat_screen.dart';
import 'package:dsh_app/ui/common/side_insets.dart';
import 'package:dsh_app/ui/features/all_features_page.dart';
import 'package:dsh_app/ui/hive/hive_page.dart';
import 'package:dsh_app/ui/settings/settings_screen.dart';
import 'package:dsh_app/ui/shell/home_shell.dart';
import 'package:dsh_app/ui/shell/session_search_page.dart';
import 'package:dsh_app/ui/shell/sessions_drawer.dart';
import 'package:dsh_app/ui/shell/usage_upgrade_notice.dart';
import 'package:dsh_app/ui/theme/theme.dart';
import 'package:dsh_app/ui/workspace/directory_picker.dart';
import 'package:dsh_app/usage/usage_net.dart';
import 'package:dsh_app/usage/usage_stats.dart';
import 'package:dsh_client/dsh_client.dart';
import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart' show RendererBinding, SemanticsAction;
import 'package:flutter/services.dart';
import 'package:flutter_localizations/flutter_localizations.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:shared_preferences/shared_preferences.dart';

import '../chat/support/composer_fakes.dart' show FakeRpcCarrier;
import '../chat/support/harness.dart';
import '../shell/adaptive/support.dart';
import '../usage/support.dart';
import 'support.dart';

Future<void> _settle(WidgetTester tester) async {
  for (var i = 0; i < 40; i++) {
    await tester.pump(const Duration(milliseconds: 16));
  }
}

Future<void> _command(WidgetTester tester, LogicalKeyboardKey key) async {
  await tester.sendKeyDownEvent(LogicalKeyboardKey.controlLeft);
  await tester.sendKeyEvent(key);
  await tester.sendKeyUpEvent(LogicalKeyboardKey.controlLeft);
  await _settle(tester);
}

Future<ProviderContainer> _pump(WidgetTester tester, {FakeComputer? fake, bool firstRunDone = true}) async {
  useDesktop(tester, const Size(1280, 800));
  mockClipboard(tester);
  await tester.pumpWidget(
    desktopApp(
      overrides: desktopOverrides(fake: fake, firstRunDone: firstRunDone),
    ),
  );
  await _settle(tester);
  return ProviderScope.containerOf(tester.element(find.byType(Scaffold).first));
}

double _sidebarWidth(WidgetTester tester) => tester.getSize(find.byType(DesktopSidebar)).width;

bool _onScreen(WidgetTester tester, Finder finder) => finder.hitTestable().evaluate().isNotEmpty;

class _Road extends LoopbackRoad {
  _Road() : super(() => throw StateError('unused'));
  final host = _Host();
  @override
  Future<AgentsAddress> connectAgents() async => host;
}

class _Host extends AgentsAddress {
  _Host() : super(uri: Uri.parse('http://127.0.0.1:9'), token: 'test');
  final gate = Completer<void>();
  int wakes = 0;
  bool broken = false;
  @override
  DshConnection connect() => _Connection(this);
}

class _Connection extends DshConnection {
  _Connection(this.host) : super(host.uri);
  final _Host host;

  DshHttpResponse _reply(Map<String, Object?> data) =>
      DshHttpResponse(200, 'application/json', utf8.encode(jsonEncode(data)));

  @override
  Future<DshHttpResponse> get(
    String path, {
    Map<String, String>? query,
    Map<String, String>? headers,
    Duration? timeout,
    bool followRedirects = true,
    int? maxResponseBytes,
  }) async {
    if (path == '/dsh-go/v1/agent-host') return _reply({'v': 1, 'version': 'test'});
    return _reply({'v': 1, 'installed': true, 'running': host.broken});
  }

  @override
  Future<DshHttpResponse> postJson(String path, Object? body, {Duration? timeout}) async {
    expectSync(path, '/dsh-go/v1/dsh');
    expectSync(body, {'action': 'start'});
    host.wakes++;
    await host.gate.future;
    return _reply({'v': 1, 'installed': true, 'running': true, 'port': 4000, 'token': 'test'});
  }
}

Future<(_Host, ProviderContainer)> _lazyFrame(WidgetTester tester, {bool broken = false}) async {
  useDesktop(tester, const Size(1280, 800));
  mockClipboard(tester);
  final road = _Road()..host.broken = broken;
  final link = ComputerLink(
    road: road,
    autoStartDsh: false,
    connectClient: ({required baseUri, required token, required hostHeader}) async =>
        DshClient.withCarrier(FakeRpcCarrier({})),
  );
  await tester.pumpWidget(
    desktopApp(
      overrides: [
        for (final o in desktopOverrides(dsh: broken ? const DshPresence(installed: true, running: true) : sampleDsh))
          if (o.origin != activeConnectionProvider &&
              o.origin != sessionsProvider &&
              o.origin != settingsProvider &&
              o.origin != currentSessionProvider)
            o,
        sessionsProvider.overrideWith(FakeSessions.new),
        settingsProvider.overrideWith(() => TestSettings(const AppSettings(loaded: true, hardwareEnterSends: true))),
        defaultHostProvider.overrideWithValue(HostRef.thisComputer),
        localDrivesProvider.overrideWith((ref) async => [r'E:\']),
        hostLinkProvider(HostRef.thisComputer).overrideWith((ref) {
          ref.onDispose(link.close);
          return link;
        }),
      ],
    ),
  );
  await _settle(tester);
  final container = ProviderScope.containerOf(tester.element(find.byType(Scaffold).first));
  expect(container.read(activeConnectionProvider).value?.hasDsh, isFalse);
  return (road.host, container);
}

void main() {
  setUpAll(loadDesktopFonts);
  setUp(() {
    SharedPreferences.setMockInitialValues({});
    freezeClocks();
  });
  tearDown(thawClocks);

  testWidgets('restored chat, settings, devices, agents and hide/resume are passive for 60s', (tester) async {
    SharedPreferences.setMockInitialValues({'last_session_selection': '{"host":"computer:this","sessionId":"s1"}'});
    final (host, container) = await _lazyFrame(tester);
    expect(container.read(currentSessionProvider), 's1');
    await tester.pump(const Duration(seconds: 60));
    await _command(tester, LogicalKeyboardKey.digit3);
    await _command(tester, LogicalKeyboardKey.comma);
    await _command(tester, LogicalKeyboardKey.digit4);
    await container.read(agentBackendChoiceProvider.notifier).select('acp:agy');
    await _command(tester, LogicalKeyboardKey.digit1);
    await container.read(agentBackendChoiceProvider.notifier).select(null);
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.hidden);
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
    await _settle(tester);
    expect(host.wakes, 0);
  });

  testWidgets('the agents-only sidebar opens the workspace picker without starting Web', (tester) async {
    final (host, _) = await _lazyFrame(tester);
    final switcher = find.descendant(
      of: find.byType(DesktopSidebar),
      matching: find.text(appL10n.remoteWorkspaceAllChats),
    );
    expect(switcher, findsOneWidget);
    await tester.tap(switcher);
    await _settle(tester);
    await tester.tap(find.text(appL10n.remoteWorkspaceAdd));
    await _settle(tester);
    expect(find.text(r'E:\'), findsOneWidget);
    expect(host.wakes, 0);
  });

  testWidgets('a running Web without an endpoint is not reported idle or ready', (tester) async {
    final (host, container) = await _lazyFrame(tester, broken: true);
    expect(container.read(dshReadinessProvider)?.ready, isFalse);
    expect(find.text(appL10n.commonEngineUnreachable), findsOneWidget);
    expect(find.text(appL10n.computerStartDsh), findsNothing);
    expect(host.wakes, 0);
  });

  for (final action in ['new', 'existing', 'manual', 'title', 'shortcut', 'archive']) {
    testWidgets('explicit $action waits for Web before continuing', (tester) async {
      final (host, container) = await _lazyFrame(tester);
      switch (action) {
        case 'new':
          await _command(tester, LogicalKeyboardKey.keyN);
        case 'existing':
          container.read(currentSessionProvider.notifier).select('s1');
        case 'manual':
          await tester.tap(find.text(appL10n.computerStartDsh));
        case 'title':
          await tester.tap(find.byKey(const ValueKey('desktop-title-search')));
        case 'shortcut':
          await _command(tester, LogicalKeyboardKey.keyK);
        case 'archive':
          await tester.tap(find.byTooltip(appL10n.shellChatList));
          await _settle(tester);
          await tester.tap(find.text(appL10n.shellArchived));
      }
      await _settle(tester);
      expect(host.wakes, 1);
      expect(find.byType(SessionSearchPage), findsNothing);
      host.gate.complete();
      await _settle(tester);
      expect(container.read(activeConnectionProvider).value?.hasDsh, isTrue);
      if (['title', 'shortcut', 'archive'].contains(action)) {
        expect(tester.widget<SessionSearchPage>(find.byType(SessionSearchPage)).archivedOnly, action == 'archive');
      }
    });
  }

  testWidgets('a failed search never opens an empty page or drops the agent connection', (tester) async {
    final (host, container) = await _lazyFrame(tester);
    final agents = container.read(activeConnectionProvider).value!.client;
    await _command(tester, LogicalKeyboardKey.keyK);
    host.gate.completeError(StateError('start refused'));
    await _settle(tester);
    expect(find.textContaining('start refused'), findsOneWidget);
    expect(find.byType(SessionSearchPage), findsNothing);
    expect(container.read(activeConnectionProvider).value!.client, same(agents));
  });

  for (final outcome in ['send', 'failure', 'switch', 'edit']) {
    testWidgets('first DSH submit keeps its draft during startup: $outcome', (tester) async {
      final (host, container) = await _lazyFrame(tester);
      final input = find.byType(TextField).last;
      await tester.enterText(input, 'hello');
      await tester.pump();
      await tester.sendKeyEvent(LogicalKeyboardKey.enter);
      await tester.sendKeyEvent(LogicalKeyboardKey.enter);
      await tester.pump();
      expect(host.wakes, 1);
      expect(tester.widget<TextField>(input).controller!.text, 'hello');
      if (outcome == 'switch') container.read(activeHostProvider.notifier).select(const HostRef.computer('other'));
      if (outcome == 'edit') await tester.enterText(input, 'edited');
      if (outcome == 'failure') {
        host.gate.completeError(StateError('start refused'));
      } else {
        host.gate.complete();
      }
      await _settle(tester);
      final sessions = container.read(sessionsProvider.notifier) as FakeSessions;
      expect(sessions.creates, outcome == 'send' ? 1 : 0);
      if (outcome == 'send') {
        final chat = container.read(chatProvider(sessions.created).notifier) as FakeChatController;
        expect(chat.sent, ['hello']);
      } else if (outcome != 'switch') {
        expect(tester.widget<TextField>(input).controller!.text, outcome == 'edit' ? 'edited' : 'hello');
        if (outcome == 'failure') expect(find.textContaining('start refused'), findsOneWidget);
      }
    });
  }

  testWidgets('Ctrl+1…4 change the part in front and keep the one left', (tester) async {
    final container = await _pump(tester);
    expect(container.read(desktopSectionProvider), DesktopSection.chat);

    await _command(tester, LogicalKeyboardKey.digit2);
    expect(container.read(desktopSectionProvider), DesktopSection.hive);
    expect(_onScreen(tester, find.byType(HivePage)), isTrue);

    await _command(tester, LogicalKeyboardKey.digit3);
    expect(container.read(desktopSectionProvider), DesktopSection.devices);
    expect(_onScreen(tester, find.byType(HivePage)), isFalse);
    // Kept, only out of sight.
    expect(find.byType(HivePage, skipOffstage: false), findsOneWidget);

    await _command(tester, LogicalKeyboardKey.digit1);
    expect(container.read(desktopSectionProvider), DesktopSection.chat);
    expect(tester.takeException(), isNull);
  });

  testWidgets('settings push beside the sidebar; Esc comes back', (tester) async {
    await _pump(tester);
    await _command(tester, LogicalKeyboardKey.comma);
    expect(_onScreen(tester, find.byType(SettingsScreen)), isTrue);
    // The sidebar stays where it was, beside the page.
    expect(_onScreen(tester, find.byType(DesktopSidebar)), isTrue);
    expect(tester.getTopLeft(find.byType(SettingsScreen)).dx, greaterThanOrEqualTo(_sidebarWidth(tester)));

    await tester.sendKeyEvent(LogicalKeyboardKey.escape);
    await _settle(tester);
    expect(find.byType(SettingsScreen), findsNothing);
    expect(tester.takeException(), isNull);
  });

  testWidgets('all features button pushes AllFeaturesPage beside the sidebar; deduplicates and works folded', (
    tester,
  ) async {
    await _pump(tester);
    final featuresButton = find.byKey(const ValueKey('desktop-sidebar-features'));
    expect(_onScreen(tester, featuresButton), isTrue);

    await tester.tap(featuresButton);
    await _settle(tester);
    expect(_onScreen(tester, find.byType(AllFeaturesPage)), isTrue);
    expect(_onScreen(tester, find.byType(DesktopSidebar)), isTrue);
    expect(tester.getTopLeft(find.byType(AllFeaturesPage)).dx, greaterThanOrEqualTo(_sidebarWidth(tester)));

    // Tapping again while open does not push a duplicate route.
    await tester.tap(featuresButton);
    await _settle(tester);
    await tester.sendKeyEvent(LogicalKeyboardKey.escape);
    await _settle(tester);
    expect(find.byType(AllFeaturesPage), findsNothing);

    // Folded to 68px: button remains accessible without overflow and pushes beside the folded sidebar.
    await _command(tester, LogicalKeyboardKey.keyB);
    expect(_sidebarWidth(tester), DesktopLayout.foldedWidth);
    expect(_onScreen(tester, featuresButton), isTrue);
    await tester.tap(featuresButton);
    await _settle(tester);
    expect(_onScreen(tester, find.byType(AllFeaturesPage)), isTrue);
    expect(tester.getTopLeft(find.byType(AllFeaturesPage)).dx, greaterThanOrEqualTo(DesktopLayout.foldedWidth));

    await tester.sendKeyEvent(LogicalKeyboardKey.escape);
    await _settle(tester);
    expect(find.byType(AllFeaturesPage), findsNothing);
    expect(tester.takeException(), isNull);
  });

  testWidgets('opening all features from Devices switches to Chat so conversation shortcuts return to chat', (
    tester,
  ) async {
    final container = await _pump(tester);
    await _command(tester, LogicalKeyboardKey.digit3);
    expect(container.read(desktopSectionProvider), DesktopSection.devices);

    await tester.tap(find.byKey(const ValueKey('desktop-sidebar-features')));
    await _settle(tester);
    expect(container.read(desktopSectionProvider), DesktopSection.chat);
    expect(_onScreen(tester, find.byType(AllFeaturesPage)), isTrue);

    // Tapping the current-conversation card pops back into the active Chat section, not Devices.
    await tester.tap(find.descendant(of: find.byType(AllFeaturesPage), matching: find.text('修复登录重复提交')));
    await _settle(tester);
    expect(find.byType(AllFeaturesPage), findsNothing);
    expect(container.read(desktopSectionProvider), DesktopSection.chat);
    expect(tester.takeException(), isNull);
  });

  testWidgets('Ctrl+N starts a new conversation', (tester) async {
    final container = await _pump(tester);
    expect(container.read(currentSessionProvider), 's1');
    await _command(tester, LogicalKeyboardKey.keyN);
    expect(container.read(currentSessionProvider), isNull);
  });

  testWidgets('the sidebar folds to 68 and back, by key and by the title bar', (tester) async {
    await _pump(tester);
    expect(_sidebarWidth(tester), DesktopLayout.defaultWidth);

    await _command(tester, LogicalKeyboardKey.keyB);
    expect(_sidebarWidth(tester), DesktopLayout.foldedWidth);
    // Folded, the conversations' words are gone.
    expect(_onScreen(tester, find.text('给设置页加深色模式')), isFalse);

    await tester.tap(find.byTooltip('展开侧栏'));
    await _settle(tester);
    expect(_sidebarWidth(tester), DesktopLayout.defaultWidth);
    expect(_onScreen(tester, find.text('给设置页加深色模式')), isTrue);
  });

  testWidgets('dragging its edge resizes the sidebar, within bounds', (tester) async {
    final container = await _pump(tester);
    final edge = Offset(_sidebarWidth(tester), 400);

    // Hover either side of the 1px hairline inside the 9px handle.
    final mouse = await tester.createGesture(kind: PointerDeviceKind.mouse, pointer: 1);
    await mouse.addPointer(location: Offset.zero);
    addTearDown(mouse.removePointer);
    await mouse.moveTo(edge + const Offset(-3, 0));
    await tester.pump();
    expect(RendererBinding.instance.mouseTracker.debugDeviceActiveCursor(1), SystemMouseCursors.resizeColumn);
    await mouse.moveTo(edge + const Offset(4, 0));
    await tester.pump();
    expect(RendererBinding.instance.mouseTracker.debugDeviceActiveCursor(1), SystemMouseCursors.resizeColumn);

    // Start dragging from the left side of the handle (outside the 1px hairline itself).
    final drag = await tester.startGesture(edge + const Offset(-3, 0), kind: PointerDeviceKind.mouse);
    await drag.moveBy(const Offset(40, 0));
    await drag.moveBy(const Offset(40, 0));
    await drag.up();
    await _settle(tester);
    final wider = container.read(desktopLayoutProvider).sidebarWidth;
    expect(wider, greaterThan(DesktopLayout.defaultWidth + 30));
    expect(_sidebarWidth(tester), wider);

    // Start dragging from the right side, overshoot maxWidth, and pull back slightly while still past maxWidth.
    final far = await tester.startGesture(Offset(_sidebarWidth(tester) + 4, 400), kind: PointerDeviceKind.mouse);
    for (var i = 0; i < 6; i++) {
      await far.moveBy(const Offset(60, 0));
    }
    expect(container.read(desktopLayoutProvider).sidebarWidth, DesktopLayout.maxWidth);
    await far.moveBy(const Offset(-40, 0));
    await far.up();
    await _settle(tester);
    expect(container.read(desktopLayoutProvider).sidebarWidth, DesktopLayout.maxWidth);

    // Gradually drag well past minWidth to trigger auto-fold.
    final foldDrag = await tester.startGesture(Offset(_sidebarWidth(tester) - 3, 400), kind: PointerDeviceKind.mouse);
    for (var i = 0; i < 14; i++) {
      await foldDrag.moveBy(const Offset(-20, 0));
    }
    await foldDrag.up();
    await _settle(tester);
    expect(container.read(desktopLayoutProvider).folded, isTrue);
    expect(_sidebarWidth(tester), DesktopLayout.foldedWidth);
  });

  testWidgets('double-tapping the sidebar handle folds it', (tester) async {
    final container = await _pump(tester);
    final target = Offset(_sidebarWidth(tester) + 3, 400);
    await tester.tapAt(target);
    await tester.pump(const Duration(milliseconds: 50));
    await tester.tapAt(target);
    await _settle(tester);
    expect(container.read(desktopLayoutProvider).folded, isTrue);
    expect(_sidebarWidth(tester), DesktopLayout.foldedWidth);
  });

  testWidgets('auto-folding by drag persists both the narrowed width and folded state', (tester) async {
    SharedPreferences.setMockInitialValues({
      DesktopLayoutController.widthKey: DesktopLayout.defaultWidth,
      DesktopLayoutController.foldedKey: false,
    });
    useDesktop(tester, const Size(1280, 800));
    mockClipboard(tester);
    await tester.pumpWidget(
      desktopApp(overrides: desktopOverrides(persistLayout: true)),
    );
    await _settle(tester);

    final foldDrag = await tester.startGesture(Offset(_sidebarWidth(tester) - 3, 400), kind: PointerDeviceKind.mouse);
    for (var i = 0; i < 14; i++) {
      await foldDrag.moveBy(const Offset(-20, 0));
    }
    await foldDrag.up();
    await _settle(tester);

    final prefs = await SharedPreferences.getInstance();
    expect(prefs.getBool(DesktopLayoutController.foldedKey), isTrue);
    expect(prefs.getDouble(DesktopLayoutController.widthKey), DesktopLayout.minWidth);
  });

  testWidgets('sidebar scrollbar clears the resize strip without changing other pages', (tester) async {
    await _pump(tester);
    final sidebarCtx = tester.element(find.byType(DesktopSidebar));
    final pageCtx = tester.element(find.byType(Navigator).last);
    expect(ScrollbarTheme.of(sidebarCtx).crossAxisMargin, 6.0);
    expect(ScrollbarTheme.of(pageCtx).crossAxisMargin, 2.0);
  });

  testWidgets('semantics horizontal scroll actions resize the sidebar', (tester) async {
    final handle = tester.ensureSemantics();
    try {
      final container = await _pump(tester);
      final start = container.read(desktopLayoutProvider).sidebarWidth;
      final node = tester.getSemantics(find.bySemanticsLabel('拖动调整侧栏宽度'));
      node.owner!.performAction(node.id, SemanticsAction.scrollRight);
      await _settle(tester);
      final widened = container.read(desktopLayoutProvider).sidebarWidth;
      expect(widened, greaterThan(start));
      node.owner!.performAction(node.id, SemanticsAction.scrollLeft);
      await _settle(tester);
      expect(container.read(desktopLayoutProvider).sidebarWidth, lessThan(widened));
    } finally {
      handle.dispose();
    }
  });

  testWidgets('a right click on a conversation does what a long press does', (tester) async {
    await _pump(tester);
    final row = find.text('给设置页加深色模式');
    await tester.tap(row, buttons: kSecondaryMouseButton, kind: PointerDeviceKind.mouse);
    await _settle(tester);
    // The conversation's actions, titled with it.
    expect(find.text('重命名'), findsOneWidget);
    expect(find.text('给设置页加深色模式'), findsNWidgets(2));
  });

  testWidgets('a phone taking the code turns it into that phone', (tester) async {
    final fake = FakeComputer(
      ThisComputer(
        phase: ThisComputerPhase.ready,
        gateway: sampleGateway(devices: const []),
      ),
    );
    await _pump(tester, fake: fake);
    await _command(tester, LogicalKeyboardKey.digit3);
    // Opening the page opens the computer to pairing.
    expect(fake.calls, contains('pair'));
    expect(find.textContaining('后失效'), findsOneWidget);

    fake.arrive(GatewayDevice(id: 'p9', name: 'Pixel 9', platform: 'android', online: true, path: GatewayPath.lan));
    await _settle(tester);
    expect(find.text('已连上'), findsOneWidget);
    expect(find.text('Pixel 9'), findsNWidgets(2));

    fake.calls.clear();
    await tester.tap(find.text('再连一台'));
    await _settle(tester);
    expect(fake.calls, ['pair']);
    expect(find.text('已连上'), findsNothing);
  });

  testWidgets('the first run goes through its four steps, the phone skippable', (tester) async {
    final container = await _pump(tester, firstRunDone: false);
    expect(find.byType(DesktopFirstRun), findsOneWidget);
    expect(find.byType(DesktopSidebar), findsNothing);
    for (var i = 0; i < 6; i++) {
      await tester.pump(const Duration(milliseconds: 300));
    }
    expect(find.text('Claude Code'), findsOneWidget);
    expect(find.text('登录'), findsOneWidget);
    expect(find.text('安装'), findsOneWidget);

    await tester.tap(find.text('下一步'));
    await _settle(tester);
    expect(find.byKey(const ValueKey('wizard-theme-dark')), findsOneWidget);
    await tester.tap(find.text('下一步'));
    await _settle(tester);
    await tester.tap(find.text('跳过'));
    await _settle(tester);
    await tester.tap(find.widgetWithText(FilledButton, '开始'));
    await _settle(tester);
    expect(container.read(desktopFirstRunDoneProvider), isTrue);
    expect(find.byType(DesktopSidebar), findsOneWidget);
  });

  testWidgets('first run frames inside a centered glass card and defers UsageUpgradeNotice until done', (tester) async {
    final wasActive = UsageBuild.active;
    UsageBuild.active = true;
    addTearDown(() => UsageBuild.active = wasActive);

    useDesktop(tester, const Size(1180, 760));
    mockClipboard(tester);
    final http = FakeUsageHttp();
    AppLocale.use(AppLocale.zhCN);
    addTearDown(() => AppLocale.use(AppLocale.zhCN));

    await tester.pumpWidget(
      ProviderScope(
        overrides: [
          ...desktopOverrides(firstRunDone: false),
          usageClockProvider.overrideWithValue(() => desktopNow),
          usageHttpProvider.overrideWithValue(http),
          usageDeviceProvider.overrideWithValue(() async => testDevice),
          usageLanguageProvider.overrideWithValue(() => 'zh'),
          usageResumesProvider.overrideWithValue((_) => () {}),
          phoneChannelProvider.overrideWithValue(NoPhone()),
        ],
        child: MaterialApp(
          debugShowCheckedModeBanner: false,
          theme: testTheme(Brightness.light),
          darkTheme: testTheme(Brightness.dark),
          locale: AppLocale.zhCN,
          supportedLocales: AppLocale.supported,
          localizationsDelegates: const [L10n.delegate, ...GlobalMaterialLocalizations.delegates],
          builder: (context, child) => MirroredSideInsets(child: child!),
          home: UsageUpgradeNotice(
            child: HomeShell(chatBuilder: (openDrawer) => ChatScreen(onOpenDrawer: openDrawer, backdrop: false)),
          ),
        ),
      ),
    );
    await _settle(tester);

    final firstRun = find.byType(DesktopFirstRun);
    expect(firstRun, findsOneWidget);
    final card = find.descendant(of: firstRun, matching: find.byType(GlassSurface)).first;
    final cardRect = tester.getRect(card);
    expect(cardRect.width, lessThanOrEqualTo(700));
    expect(cardRect.left, moreOrLessEquals(1180 - cardRect.right, epsilon: 0.5));

    // Notice stays suppressed throughout desktop first run.
    await tester.pump(const Duration(seconds: 5));
    await tester.pump(const Duration(milliseconds: 400));
    expect(find.byKey(const ValueKey('usage-upgrade-notice')), findsNothing);
    final container = ProviderScope.containerOf(tester.element(find.byType(Scaffold).first));
    expect(container.read(usageStatsProvider).noticed, isFalse);

    // Finish first run: the compact frosted usage notice appears on the main desktop frame.
    await tester.tap(find.text('下一步'));
    await _settle(tester);
    await tester.tap(find.text('下一步'));
    await _settle(tester);
    await tester.tap(find.text('跳过'));
    await _settle(tester);
    await tester.tap(find.widgetWithText(FilledButton, '开始'));
    await _settle(tester);
    expect(find.byType(DesktopSidebar), findsOneWidget);

    await tester.pump(const Duration(seconds: 2));
    await tester.pump(const Duration(milliseconds: 400));
    final notice = find.byKey(const ValueKey('usage-upgrade-notice'));
    expect(notice, findsOneWidget);
    final noticeGlass = find.descendant(of: notice, matching: find.byType(GlassSurface));
    expect(noticeGlass, findsOneWidget);
    expect(tester.getRect(noticeGlass).width, lessThanOrEqualTo(480));

    await tester.tap(find.byKey(const ValueKey('usage-upgrade-off')));
    await _settle(tester);
    expect(find.byKey(const ValueKey('usage-upgrade-notice')), findsNothing);
    expect(container.read(usageStatsProvider).enabled, isFalse);
    expect(tester.takeException(), isNull);
  });

  testWidgets('Shift+Enter breaks the line in the composer, Enter sends', (tester) async {
    await _pump(tester);
    await tester.enterText(find.byType(TextField).last, 'one');
    await tester.sendKeyDownEvent(LogicalKeyboardKey.shiftLeft);
    await tester.sendKeyEvent(LogicalKeyboardKey.enter);
    await tester.sendKeyUpEvent(LogicalKeyboardKey.shiftLeft);
    await tester.pump();
    expect(tester.widget<TextField>(find.byType(TextField).last).controller!.text, 'one\n');
  });

  testWidgets('phones keep their layout', (tester) async {
    usePhoneView(tester);
    await tester.pumpWidget(homeApp());
    await pumpFrames(tester, 4);
    expect(find.byType(DesktopSidebar), findsNothing);
    expect(find.byType(SessionsDrawer, skipOffstage: false), findsWidgets);
  });
}
