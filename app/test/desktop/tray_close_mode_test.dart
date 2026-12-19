import 'dart:async';
import 'dart:convert';

import 'package:dsh_app/desktop/window.dart';
import 'package:dsh_app/main.dart' show canReleaseDesktopUi;
import 'package:dsh_app/state/account_state.dart';
import 'package:dsh_app/state/attachments.dart';
import 'package:dsh_app/state/composer_quote.dart';
import 'package:dsh_app/state/draft_store.dart';
import 'package:dsh_app/state/voice_state.dart';
import 'package:dsh_app/state/subscriptions_state.dart';
import 'package:dsh_app/ui/providers/subscription_sheet.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:shared_preferences/shared_preferences.dart';

import '../providers/support.dart' show FakeSubscriptionBackend;
import '../shell/golden_harness.dart' show goldenApp;

class _Login extends AccountController {
  @override
  AccountState build() => const AccountState(phase: AccountPhase.signingIn);
}

void main() {
  final messenger = TestWidgetsFlutterBinding.ensureInitialized().defaultBinaryMessenger;
  final window = DesktopWindow.instance;
  const native = MethodChannel('dsh/windows');
  const manager = MethodChannel('window_manager');
  const smart = Duration(minutes: 10);
  const retry = Duration(seconds: 30);
  final calls = <String>[];
  late bool visible;
  late Object tray;
  var trayAlive = true;
  late Future<String> Function() release;
  var destroyAck = true;
  Completer<bool>? cancelling;

  Future<void> notify(String action) => messenger.handlePlatformMessage(
    'dsh/windows',
    const StandardMethodCodec().encodeMethodCall(MethodCall('onTrayAction', action)),
    (_) {},
  );

  setUp(() {
    SharedPreferences.setMockInitialValues({});
    calls.clear();
    visible = false;
    tray = 'standalone';
    trayAlive = true;
    destroyAck = true;
    cancelling = null;
    release = () async => 'accepted';
    window.debugReset();
    window.debugUseNativeWindowsTray = true;
    window.debugQuitGrace = Duration.zero;
    window.debugExit = (code) => calls.add('exit:$code');
    window.onBeforeQuit = () async {
      calls.add('stopForQuit');
      return true;
    };
    messenger.setMockMethodCallHandler(native, (call) async {
      calls.add(call.method);
      if (call.method == 'trayInit') return tray;
      if (call.method == 'trayDestroy') return destroyAck;
      if (call.method == 'trayUiReleasing') return release();
      if (call.method == 'trayUiReleaseCancel' && cancelling != null) return cancelling!.future;
      return trayAlive;
    });
    messenger.setMockMethodCallHandler(manager, (call) async {
      calls.add(call.method);
      if (call.method == 'isVisible') return visible;
      if (call.method == 'isMinimized') return false;
      return null;
    });
  });
  tearDown(() {
    window.debugReset();
    messenger.setMockMethodCallHandler(native, null);
    messenger.setMockMethodCallHandler(manager, null);
  });

  Future<void> hide(WidgetTester tester, [TrayCloseMode? mode]) async {
    await window.debugInitTray();
    if (mode != null) await window.setTrayCloseMode(mode);
    window.close();
    await tester.pump();
    await tester.pump(Duration.zero);
  }

  void released() {
    expect(calls, containsAllInOrder(['hide', 'isVisible', 'trayUiReleasing', 'destroy', 'exit:0']));
    expect(calls, isNot(contains('stopForQuit')));
    expect(calls, isNot(contains('trayDestroy')));
  }

  testWidgets('default Smart keeps the Host and tray after exactly ten hidden minutes', (tester) async {
    await hide(tester);
    await tester.pump(const Duration(seconds: 599));
    expect(calls, isNot(contains('trayUiReleasing')));
    await tester.pump(const Duration(seconds: 1));
    released();
  });

  testWidgets('recovered standalone tray enables Smart release again', (tester) async {
    await hide(tester);
    await notify('unavailable');
    await tester.pump();
    expect(window.standaloneTray.value, isFalse);
    await notify('restored_standalone');
    await tester.pump();
    expect(window.isTrayReady && window.standaloneTray.value, isTrue);
    expect(calls, contains('trayUpdate'));
    window.close();
    await tester.pump();
    await tester.pump(smart);
    released();
  });

  testWidgets('lost ACK shows UI even if cancellation reaches the tray', (tester) async {
    release = () async => 'lost';
    await hide(tester, TrayCloseMode.eco);
    expect(calls, containsAllInOrder(['trayUiReleaseCancel', 'show']));
    expect(window.isTrayReady, isFalse);
    expect(window.standaloneTray.value, isFalse);
    expect(calls, isNot(contains('destroy')));
  });

  testWidgets('post-ACK abort with a failed cancel waits for actual tray ownership', (tester) async {
    final ack = Completer<String>();
    release = () => ack.future;
    await hide(tester, TrayCloseMode.eco);
    await window.bringForward();
    trayAlive = false;
    ack.complete('accepted');
    await tester.pump();
    expect(calls, contains('trayUiReleaseCancel'));
    expect(calls, isNot(contains('destroy')));
    expect(window.isTrayReady, isFalse);
    expect(window.standaloneTray.value, isFalse);
    trayAlive = true;
    await notify('restored_builtin');
    await tester.pump();
    expect(window.isTrayReady, isTrue);
    expect(window.standaloneTray.value, isFalse);
  });

  testWidgets('late successful cancellation still reconciles after the Dart timeout', (tester) async {
    final ack = Completer<String>();
    release = () => ack.future;
    cancelling = Completer<bool>();
    await hide(tester, TrayCloseMode.eco);
    await window.bringForward();
    ack.complete('accepted');
    await tester.pump();
    await tester.pump(const Duration(seconds: 2));
    cancelling!.complete(true);
    await tester.pump();
    expect(calls, containsAllInOrder(['trayUiReleaseCancel', 'show', 'trayRecover']));
    expect(window.isTrayReady, isFalse);
    await notify('restored_standalone');
    await tester.pump();
    expect(window.isTrayReady && window.standaloneTray.value, isTrue);
    expect(calls, isNot(contains('destroy')));
  });

  testWidgets('Hot Quit keeps a failed trayDestroy retryable', (tester) async {
    await window.debugInitTray();
    destroyAck = false;
    await window.quit();
    expect(calls, containsAllInOrder(['trayDestroy', 'show', 'trayQuitCancel']));
    expect(calls, isNot(contains('exit:0')));
    expect(window.isTrayReady && window.standaloneTray.value, isTrue);
    destroyAck = true;
    await window.quit();
    expect(calls.where((c) => c == 'trayDestroy'), hasLength(2));
    expect(calls.where((c) => c == 'exit:0'), hasLength(1));
  });

  testWidgets('instant stays warm indefinitely', (tester) async {
    await hide(tester, TrayCloseMode.instant);
    await tester.pump(const Duration(days: 1));
    expect(calls.last, 'hide');
  });

  testWidgets('missing standalone tray falls back to the built-in icon without release', (tester) async {
    tray = true;
    await hide(tester, TrayCloseMode.eco);
    await tester.pump(smart);
    expect(window.isTrayReady, isTrue);
    expect(window.standaloneTray.value, isFalse);
    expect(calls.last, 'hide');
  });

  testWidgets('eco retains Flutter without affirmative ACK', (tester) async {
    release = () => Completer<String>().future;
    await hide(tester, TrayCloseMode.eco);
    expect(calls.last, 'trayUiReleasing');
    await tester.pump(const Duration(milliseconds: 350));
    expect(calls, contains('trayUiReleaseCancel'));
    expect(calls, isNot(contains('destroy')));
    expect(calls, isNot(contains('exit:0')));
    await window.bringForward();
  });

  testWidgets('bringForward during tray ACK cancels native release', (tester) async {
    final ack = Completer<String>();
    release = () => ack.future;
    await hide(tester, TrayCloseMode.eco);
    expect(calls.last, 'trayUiReleasing');
    await window.bringForward();
    ack.complete('accepted');
    await tester.pump();
    expect(calls, containsAllInOrder(['show', 'trayUiReleaseCancel']));
    expect(calls, isNot(contains('setPreventClose')));
    expect(calls, isNot(contains('destroy')));
    expect(calls, isNot(contains('exit:0')));
  });

  for (final loss in ['update', 'unavailable', 'release']) {
    testWidgets('hidden standalone tray loss via $loss shows UI and resets settings', (tester) async {
      await hide(tester);
      trayAlive = false;
      switch (loss) {
        case 'update':
          await window.refreshTrayMenu();
        case 'release':
          release = () async => 'lost';
          await tester.pump(smart);
        case 'unavailable':
          await messenger.handlePlatformMessage(
            'dsh/windows',
            const StandardMethodCodec().encodeMethodCall(const MethodCall('onTrayAction', 'unavailable')),
            (_) {},
          );
      }
      await tester.pump(smart);
      expect(window.isTrayReady, isFalse);
      expect(window.standaloneTray.value, isFalse);
      expect(calls, contains('show'));
      expect(calls, isNot(contains('destroy')));
    });
  }

  testWidgets('subscription prompt keeps Eco warm until sheet disposal', (tester) async {
    final backend = FakeSubscriptionBackend(
      steps: const [LoginStep(phase: LoginPhase.prompt, message: 'Code')],
    );
    await tester.pumpWidget(
      goldenApp(
        home: const Scaffold(body: SubscriptionLoginSheet(subscription: Subscription.claude)),
        brightness: Brightness.light,
        overrides: [subscriptionBackendProvider.overrideWithValue(backend)],
      ),
    );
    final container = ProviderScope.containerOf(tester.element(find.byType(SubscriptionLoginSheet)), listen: false);
    window.canReleaseUi = () => canReleaseDesktopUi(container);
    await hide(tester, TrayCloseMode.eco);
    expect(calls, isNot(contains('trayUiReleasing')));
    await tester.pumpWidget(
      goldenApp(
        home: const SizedBox(),
        brightness: Brightness.light,
        overrides: [subscriptionBackendProvider.overrideWithValue(backend)],
      ),
    );
    await tester.pump(retry);
    released();
  });

  testWidgets('a text edit during ACK aborts even with clear guards', (tester) async {
    final container = ProviderContainer();
    addTearDown(container.dispose);
    final drafts = container.read(draftStoreProvider.notifier);
    window.draftRevision = () => drafts.revision;
    window.saveBeforeRelease = drafts.flushForRelease;
    final ack = Completer<String>();
    release = () => ack.future;
    await hide(tester, TrayCloseMode.eco);
    expect(calls.last, 'trayUiReleasing');
    drafts.save('chat', 'new unsaved text', []);
    ack.complete('accepted');
    await tester.pump();
    expect(calls, contains('trayUiReleaseCancel'));
    expect(calls, isNot(contains('destroy')));
    await window.bringForward();
    await drafts.flush();
  });

  testWidgets('attachment admission keeps existing copies, removal is host scoped', (tester) async {
    final container = ProviderContainer();
    addTearDown(container.dispose);
    final drafts = container.read(draftStoreProvider.notifier);
    final prefix = DraftStore.agentPrefix('computer', 'a');
    DraftAttachment file() => DraftAttachment(name: 'photo', bytes: Uint8List(1));
    for (var i = 0; i < DraftStore.attachmentLimit; i++) {
      expect(drafts.save('${prefix}acp:dsh:acp:dsh/$i', '', [file()]), isTrue);
    }
    expect(drafts.save('other', '', [file()]), isFalse);
    final duplicate = container.read(draftStoreProvider).drafts.values.first.attachments;
    expect(drafts.save('other', '', duplicate), isFalse);
    await drafts.editing(() async {
      drafts.clear('${prefix}acp:dsh:acp:dsh/0');
      expect(drafts.save('other', '', [file()]), isFalse);
      expect(drafts.save('${prefix}acp:dsh:acp:dsh/0', '', duplicate), isTrue);
    }, sending: duplicate);
    expect(container.read(draftStoreProvider).drafts, hasLength(DraftStore.attachmentLimit));
    drafts.forget('1', agentHost: prefix);
    expect(drafts.save('agent:computer.ab:x:1', '', [file()]), isTrue);
    drafts.removeByPrefix(prefix);
    expect(drafts.save('${prefix}x:2', '', [file()]), isFalse);
    expect(container.read(draftStoreProvider).drafts.keys, ['agent:computer.ab:x:1']);
    await drafts.flush();
  });

  testWidgets('failed stop retains the tray and UI, permits a later quit', (tester) async {
    await window.debugInitTray();
    window.onBeforeQuit = () async => false;
    await window.quit();
    expect(calls, containsAllInOrder(['show', 'trayQuitCancel']));
    expect(calls, isNot(contains('trayDestroy')));
    expect(calls, isNot(contains('destroy')));
    window.onBeforeQuit = () async => true;
    await window.quit();
    expect(calls, containsAllInOrder(['trayDestroy', 'destroy', 'exit:0']));
  });

  testWidgets('Smart defers across a memory attachment, pending send, login UI and voice work', (tester) async {
    final container = ProviderContainer();
    addTearDown(container.dispose);
    final drafts = container.read(draftStoreProvider.notifier);
    drafts.save('a', 'text', [DraftAttachment(name: 'photo', bytes: Uint8List(20))]);
    window.canReleaseUi = () => canReleaseDesktopUi(container);
    window.saveBeforeRelease = drafts.flushForRelease;
    await hide(tester);
    await tester.pump(smart);
    expect(calls, isNot(contains('trayUiReleasing')));
    final send = Completer<void>();
    final task = drafts.editing(() => send.future);
    drafts.save('a', 'text', []);
    await tester.pump(retry);
    expect(calls, isNot(contains('trayUiReleasing')));
    send.complete();
    await task;
    final remove = drafts.watchUiTask(() => true);
    await tester.pump(retry);
    expect(calls, isNot(contains('trayUiReleasing')));
    remove();
    container.read(voiceInputActiveProvider.notifier).set(true);
    await tester.pump(retry);
    expect(calls, isNot(contains('trayUiReleasing')));
    container.read(voiceInputActiveProvider.notifier).set(false);
    await tester.pump(retry);
    released();
    expect((await SharedPreferences.getInstance()).getString(DraftStore.preferenceKey), contains('text'));
  });

  testWidgets('text eviction cannot discard an attachment or a pending quote', (tester) async {
    final container = ProviderContainer();
    addTearDown(container.dispose);
    final drafts = container.read(draftStoreProvider.notifier);
    for (var run = 0; run < 50; run++) {
      drafts.save('mixed', 'older text', [DraftAttachment(name: 'file', bytes: Uint8List(1))]);
      for (var i = 0; i <= DraftStore.limit; i++) {
        drafts.save('key$i', 'draft $i', []);
      }
      drafts.save('old', '   ', [DraftAttachment(name: 'photo', bytes: Uint8List(1))]);
      await tester.pump();
      expect(await drafts.flushForRelease(), isTrue);
      final text = jsonDecode((await SharedPreferences.getInstance()).getString(DraftStore.preferenceKey)!) as Map;
      expect(text.keys, [for (var i = DraftStore.limit; i > 0; i--) 'key$i'], reason: 'iteration $run');
      expect(canReleaseDesktopUi(container), isFalse);
      final memory = container.read(draftStoreProvider).drafts;
      expect(memory, hasLength(DraftStore.limit + 2));
      expect(memory['mixed']!.attachments, hasLength(1));
      expect(memory['old']!.attachments, hasLength(1));
      drafts.clear('mixed');
      drafts.clear('old');
      for (var i = 1; i <= DraftStore.limit; i++) {
        drafts.clear('key$i');
      }
    }
    final quotes = container.read(composerQuoteProvider.notifier);
    quotes.set('new', 'passage');
    expect(canReleaseDesktopUi(container), isFalse);
    quotes.clear('new');
    expect(canReleaseDesktopUi(container), isTrue);
    expect(await drafts.flushForRelease(), isTrue);
    expect(container.read(draftStoreProvider).drafts, isEmpty);
  });

  test('account login protects UI without starting unmounted providers', () {
    final container = ProviderContainer(overrides: [accountProvider.overrideWith(_Login.new)]);
    addTearDown(container.dispose);
    expect(canReleaseDesktopUi(container), isTrue);
    container.read(accountProvider);
    expect(canReleaseDesktopUi(container), isFalse);
    expect(container.exists(draftStoreProvider), isFalse);
  });

  for (final event in ['focus', 'restore', 'show', 'bringForward', 'visible']) {
    testWidgets('$event prevents a stale release', (tester) async {
      await hide(tester);
      switch (event) {
        case 'focus':
          window.onWindowFocus();
        case 'restore':
          window.onWindowRestore();
        case 'show':
          window.onWindowEvent('show');
        case 'bringForward':
          await window.bringForward();
        case 'visible':
          visible = true;
      }
      await tester.pump(smart);
      expect(calls, isNot(contains('trayUiReleasing')));
    });
  }

  testWidgets('eco waits for a successful draft flush and a willing tray', (tester) async {
    window.saveBeforeRelease = () async => false;
    await hide(tester, TrayCloseMode.eco);
    expect(calls, isNot(contains('trayUiReleasing')));
    window.saveBeforeRelease = () async => true;
    release = () async => 'refused';
    await tester.pump(retry);
    expect(calls.last, 'trayUiReleasing');
    expect(calls, isNot(contains('show')));
    expect(window.isTrayReady && window.standaloneTray.value, isTrue);
    release = () async => 'accepted';
    await tester.pump(retry);
    released();
  });

  testWidgets('focus while writing drafts cancels an already firing timer', (tester) async {
    final saved = Completer<bool>();
    window.saveBeforeRelease = () => saved.future;
    await hide(tester, TrayCloseMode.eco);
    window.onWindowFocus();
    saved.complete(true);
    await tester.pump();
    expect(calls, isNot(contains('trayUiReleasing')));
  });

  testWidgets('explicit quit waits for an in-flight Host start before destroying the UI', (tester) async {
    final starting = Completer<void>();
    window.onBeforeQuit = () async {
      await starting.future;
      calls.add('stopForQuit');
      return true;
    };
    await window.debugInitTray();
    final quit = window.quit();
    await tester.pump();
    await tester.pump(const Duration(seconds: 3));
    expect(calls, isNot(contains('destroy')));
    expect(calls, isNot(contains('trayDestroy')));
    starting.complete();
    await tester.pump();
    await quit;
    expect(calls, containsAllInOrder(['stopForQuit', 'destroy', 'exit:0']));
  });

  for (final fromTray in [true, false]) {
    testWidgets('explicit ${fromTray ? 'tray quit' : 'close without tray'} stops everything once', (tester) async {
      await window.debugInitTray();
      if (fromTray) {
        window.close();
        await tester.pump();
        await messenger.handlePlatformMessage(
          'dsh/windows',
          const StandardMethodCodec().encodeMethodCall(const MethodCall('onTrayAction', 'quit')),
          (_) {},
        );
      } else {
        await window.setCloseToTray(false);
        window.close();
      }
      await tester.pump(smart);
      expect(calls, containsAllInOrder(['stopForQuit', 'trayDestroy', 'destroy', 'exit:0']));
      expect(calls.where((c) => c == 'stopForQuit'), hasLength(1));
      expect(calls, isNot(contains('trayUiReleasing')));
    });
  }
}
