import 'dart:async';
import 'dart:typed_data';

import 'package:dsh_app/l10n/l10n.dart';
import 'package:dsh_app/state/attachments.dart';
import 'package:dsh_app/state/chat_state.dart';
import 'package:dsh_app/state/composer_quote.dart';
import 'package:dsh_app/state/connection_state.dart';
import 'package:dsh_app/state/draft_store.dart';
import 'package:dsh_app/state/hosts_state.dart';
import 'package:dsh_app/state/sessions_state.dart';
import 'package:dsh_app/ui/chat/chat_screen.dart';
import 'package:dsh_app/ui/chat/widgets/attachments.dart';
import 'package:dsh_app/ui/theme/app_icons.dart';
import 'package:dsh_client/dsh_client.dart';
import 'package:flutter/material.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:shared_preferences/shared_preferences.dart';

import 'support/harness.dart';
import 'support/pending_notice_harness.dart';

class _SizedAttachment extends DraftAttachment {
  _SizedAttachment(this.size) : super(name: 'held', bytes: Uint8List(1));

  @override
  final int size;
}

class _HeldWithdrawal extends FakeChatController {
  _HeldWithdrawal(super.sessionId, super.initial);
  final result = Completer<bool>();
  @override
  Future<bool> withdrawQueued(PendingPrompt prompt) {
    withdrawn.add(prompt.requestId);
    return result.future;
  }
}

class _ReconnectMux extends DshMux {
  _ReconnectMux(super.carrier);

  @override
  MuxGeneration generation = const MuxGeneration(1, 'client', '/home');

  @override
  int get lastReadyGenerationNumber => generation.number;
}

class _HeldQueueClient extends PendingNoticeClient {
  late final _mux = _ReconnectMux(carrier);
  @override
  _ReconnectMux get mux => _mux;

  @override
  Stream<SessionControlUpdate> watchSessionControl() => const Stream.empty();

  final ack = Completer<void>();

  @override
  Future<void> updateQueue(
    String sessionId,
    String itemId, {
    String? editText,
    bool remove = false,
    bool steer = false,
  }) {
    calls.add('$sessionId:$itemId:remove=$remove');
    return ack.future;
  }
}

void main() {
  for (final scenario in [
    'same-Host follow sync',
    'session deletion',
    'Host switch',
    'mux reconnect',
    'replacement Host',
    'second screen mounts before removal ACK',
  ]) {
    testWidgets('confirmed withdrawal after $scenario', (tester) async {
      SharedPreferences.setMockInitialValues({});
      final client = _HeldQueueClient();
      addTearDown(client.events.close);
      final other = _HeldQueueClient();
      addTearDown(other.events.close);
      final secondScreen = scenario == 'second screen mounts before removal ACK';
      final visible = secondScreen || scenario == 'mux reconnect' || scenario == 'replacement Host';
      final container = ProviderContainer(
        overrides: [
          if (visible)
            for (final override in ChatHarness(session: 's').overrides)
              if (override.origin != chatProvider && override.origin != activeConnectionProvider) override,
          activeConnectionProvider.overrideWith((ref) {
            final local = !visible || ref.watch(activeHostProvider).isLocal;
            return AsyncData(HostConnection(client: local ? client : other, isLocal: local));
          }),
        ],
      );
      if (!visible) addTearDown(container.dispose);
      final store = container.read(draftStoreProvider.notifier);
      container.listen(chatProvider('s'), (_, _) {});
      final chat = container.read(chatProvider('s').notifier);
      final file = DraftAttachment.sniff('queued.png', tinyPng);
      Future<void> publish() async {
        await tester.pump();
        await tester.pump(const Duration(milliseconds: 40));
      }

      client.events.add(
        SessionSnapshotEvent.fromJson('s', {
          'header': {'id': 's'},
          'cursor': 0,
          'records': <Object?>[],
          'projections': {'asOfSeq': 0, 'values': <String, Object?>{}},
        }),
      );
      client.events.add(const SessionStatusEvent('s', true));
      await publish();
      expect(await chat.send('queued', mode: SendMode.queue, attachments: [file]), isTrue);
      void splice(int seq, {bool canceled = false}) {
        client.events.add(
          SessionLogEvent.fromJson({
            'seq': seq,
            'time': 1792700000000 + seq,
            'type': 'agent/inbox/spliced',
            'data': {
              'target': 'next-turn',
              'start': 0,
              'removedCount': canceled ? 1 : 0,
              'inserted': [
                if (!canceled)
                  pendingMessage(
                    id: 'slot',
                    text: 'queued',
                    source: {'kind': 'user', 'rpcId': client.sent.single.requestId},
                  ),
              ],
              if (canceled) 'outcome': 'canceled',
            },
          }),
        );
      }

      splice(1);
      await publish();
      if (visible) {
        usePhoneView(tester);
        mockClipboard(tester);
        await tester.pumpWidget(UncontrolledProviderScope(container: container, child: testApp(const ChatScreen())));
        await pumpFrames(tester);
        await tester.tap(find.text('撤回'));
        await tester.pump();
        expect(client.calls.last, 's:slot:remove=true');
        splice(2, canceled: true);
        await publish();
        if (secondScreen) {
          final navigator = Navigator.of(tester.element(find.byType(ChatScreen)));
          unawaited(navigator.push(MaterialPageRoute<void>(builder: (_) => const ChatScreen())));
          await pumpFrames(tester);
          expect(find.byType(ChatScreen, skipOffstage: false), findsNWidgets(2));
          await tester.enterText(find.byType(TextField), 'in progress');
        } else {
          client.mux.generation = const MuxGeneration(2, 'client', '/home');
        }
        final replacement = scenario == 'replacement Host';
        if (replacement) {
          container.read(activeHostProvider.notifier).select(const HostRef.ssh('other'));
          container.read(currentSessionProvider.notifier).select('s');
          await pumpFrames(tester);
        }
        client.ack.complete();
        await pumpFrames(tester);
        ChatDraft? draft() => container.read(draftStoreProvider).drafts['s'];
        final files = replacement ? isEmpty : [same(file)];
        expect(draft()?.attachments ?? const [], files);
        final text = tester.widget<TextField>(find.byType(TextField)).controller!.text;
        expect(text, secondScreen ? 'in progress' : '');
        if (secondScreen) {
          expect(draft()!.text, 'in progress');
        } else {
          expect(find.text('已撤回，可修改后再发'), findsNothing);
        }
        await tester.enterText(find.byType(TextField), 'new text');
        expect(draft()!.attachments, files);
        if (secondScreen) {
          expect(find.byType(ComposerTray, skipOffstage: false), findsNWidgets(2));
          await tester.tap(find.descendant(of: find.byType(ComposerTray), matching: find.byIcon(AppIcons.close)));
          await pumpFrames(tester);
          expect(find.byType(ComposerTray, skipOffstage: false), findsNothing);
          expect(draft()!.attachments, isEmpty);
          expect(draft()!.text, 'new text');
        } else {
          container.read(currentSessionProvider.notifier).select('t');
          await pumpFrames(tester);
          expect(draft()!.text, 'new text');
          expect(draft()!.attachments, files);
          expect(container.read(draftStoreProvider).drafts['t']?.attachments ?? const [], isEmpty);
        }
        await tester.pumpWidget(const SizedBox());
        await store.flush();
        container.dispose();
        return;
      }
      final prompt = container.read(chatProvider('s')).pending.single;
      final receipt = chat.withdrawToDraft(prompt, store, () => fail('unexpected limit'));
      expect(client.calls.last, 's:slot:remove=true');
      splice(2, canceled: true);
      await publish();
      expect(container.read(chatProvider('s')).pending, isEmpty);
      client.events.add(SessionSyncEvent(SessionFollowEpoch()));
      await tester.pump();
      expect(container.read(chatProvider('s')).controlReady, isFalse);
      if (scenario == 'session deletion') store.forget('s');
      if (scenario == 'Host switch') container.read(activeHostProvider.notifier).select(const HostRef.ssh('other'));
      client.ack.complete();
      final confirmed = await receipt;
      await publish();
      final files = container.read(draftStoreProvider).drafts['s']?.attachments ?? const [];
      if (scenario != 'same-Host follow sync') {
        expect(confirmed, isFalse);
        expect(files, isEmpty);
        expect(store.canReleaseUi, isTrue);
        await store.flush();
        return;
      }
      expect(files, [same(file)]);
      expect(store.canReleaseUi, isFalse);
      expect(confirmed, isTrue);
      expect(container.read(chatProvider('s')).controlReady, isFalse);
      await store.flush();
    });
  }

  testWidgets('pending withdrawal reserves bytes up to the 400 MB boundary', (tester) async {
    SharedPreferences.setMockInitialValues({});
    final container = ProviderContainer();
    addTearDown(container.dispose);
    final store = container.read(draftStoreProvider.notifier);
    final file = _SizedAttachment(maxMessageBytes - 1);
    expect(store.save('held', '', [file]), isTrue);
    expect(store.reserveAttachments('S', [_SizedAttachment(2)]), isNull);
    final release = store.reserveAttachments('S', [_SizedAttachment(1)])!;
    expect(store.save('T', '', [_SizedAttachment(1)]), isFalse);
    release();
    expect(store.save('T', '', [_SizedAttachment(1)]), isTrue);
    expect(container.read(draftStoreProvider).drafts['held']!.attachments.single, same(file));
    await store.flush();
  });

  for (final scenario in [
    'empty target',
    'typed target',
    'existing origin',
    'visible edited origin',
    'full store',
    'reserved last slot',
    'failed withdrawal',
  ]) {
    testWidgets('withdrawal draft policy preserves $scenario', (tester) async {
      usePhoneView(tester);
      mockClipboard(tester);
      SharedPreferences.setMockInitialValues({});
      final oldFile = DraftAttachment.sniff('queued-file.txt', Uint8List.fromList([1, 2, 3]));
      final prompt = PendingPrompt(
        requestId: 'queued-local',
        inboxId: 'queue-slot',
        text: withQuote('old quote', 'withdrawn body'),
        time: DateTime(2026, 10, 28),
        mode: SendMode.queue,
        attachments: [oldFile],
      );
      final ui = ChatHarness(session: 'S');
      final controllers = <String, _HeldWithdrawal>{};
      await tester.pumpWidget(
        testApp(
          const ChatScreen(),
          overrides: [
            for (final override in ui.overrides)
              if (override.origin != chatProvider) override,
            chatProvider.overrideWith2(
              (id) => controllers[id] = _HeldWithdrawal(
                id,
                ChatState(loading: false, running: true, pending: id == 'S' ? [prompt] : const []),
              ),
            ),
          ],
        ),
      );
      await pumpFrames(tester);
      final container = ProviderScope.containerOf(tester.element(find.byType(ChatScreen)));
      try {
        final store = container.read(draftStoreProvider.notifier);
        DraftAttachment file() => DraftAttachment(name: 'held', bytes: Uint8List(1));
        final full = scenario == 'full store';
        final lastSlot = scenario == 'reserved last slot' || scenario == 'failed withdrawal';
        if (full || lastSlot) {
          for (var i = 0; i < DraftStore.attachmentLimit - (full ? 0 : 1); i++) {
            expect(store.save('held$i', '', [file()]), isTrue);
          }
        }
        final before = container.read(draftStoreProvider).drafts;
        await tester.tap(find.text('撤回'));
        await tester.pump();
        if (full) {
          expect(find.text(appL10n.stateDraftAttachmentLimit), findsOneWidget);
          container.read(currentSessionProvider.notifier).select('T');
          await pumpFrames(tester);
          expect(controllers['S']!.withdrawn, isEmpty);
          expect(container.read(chatProvider('S')).pending.single.attachments.single, same(oldFile));
          expect(container.read(draftStoreProvider).drafts, before);
          return;
        }
        await pumpFrames(tester);
        expect(controllers['S']!.withdrawn, ['queued-local']);
        if (scenario == 'existing origin' || scenario == 'visible edited origin') {
          await tester.enterText(find.byType(TextField), 'new origin draft');
          container.read(composerQuoteProvider.notifier).set('S', 'new origin quote');
        }
        if (scenario != 'visible edited origin') {
          container.read(currentSessionProvider.notifier).select('T');
          await pumpFrames(tester);
          if (scenario == 'typed target') {
            await tester.enterText(find.byType(TextField), 'target draft');
          }
        }
        if (lastSlot) expect(store.save('race', '', [file()]), isFalse);
        if (scenario == 'failed withdrawal') {
          controllers['S']!.result.complete(false);
          await pumpFrames(tester);
          expect(store.save('race', '', [file()]), isTrue);
          return;
        }
        controllers['S']!.result.complete(true);
        await pumpFrames(tester);
        final drafts = container.read(draftStoreProvider).drafts;
        final quotes = container.read(composerQuoteProvider);
        final shown = tester.widget<TextField>(find.byType(TextField)).controller!.text;
        if (scenario == 'visible edited origin') {
          expect(shown, 'new origin draft');
          expect(quotes['S'], 'new origin quote');
          // Existing behavior may return attachments independently of text.
          expect(find.text('queued-file.txt'), findsWidgets);
        } else {
          expect(shown, scenario == 'typed target' ? 'target draft' : isEmpty);
          expect(drafts['T']?.attachments ?? const [], isEmpty);
          expect(quotes['T'], isNull);
          expect(find.text('已撤回，可修改后再发'), findsNothing);
          if (scenario == 'existing origin') {
            expect(drafts['S']!.text, 'new origin draft');
            expect(drafts['S']!.attachments.single, same(oldFile));
            expect(quotes['S'], 'new origin quote');
          } else {
            expect(drafts['S']!.text, 'withdrawn body');
            expect(drafts['S']!.attachments.single, same(oldFile));
            expect(quotes['S'], 'old quote');
          }
        }
        expect(tester.takeException(), isNull);
      } finally {
        await tester.pumpWidget(const SizedBox());
        await tester.pump(const Duration(milliseconds: 600));
      }
    });
  }
}
