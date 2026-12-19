import 'dart:async';
import 'dart:typed_data';

import 'package:dsh_app/main.dart' show canReleaseDesktopUi;
import 'package:dsh_app/state/attachments.dart';
import 'package:dsh_app/state/connection_state.dart';
import 'package:dsh_app/state/draft_store.dart';
import 'package:dsh_app/state/hosts_state.dart';
import 'package:dsh_app/state/image_snapshots.dart';
import 'package:dsh_app/state/read_list_identity.dart';
import 'package:dsh_app/state/session_deletion_state.dart';
import 'package:dsh_app/state/sessions_state.dart';
import 'package:dsh_client/dsh_client.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:shared_preferences/shared_preferences.dart';

import '../workspace/support.dart';

class _Host extends ActiveHostController {
  @override
  HostRef build() => HostRef.local;

  void switchHost() => state = HostRef.ssh('new');
}

class _Snapshots extends ImageSnapshots {
  @override
  Future<void> removeSession(String host, String sessionId) async {}
}

class _HeldDelete implements SessionDeletionBackend {
  final receipt = Completer<void>();
  bool sent = false;

  @override
  Future<bool> supported(DshClient client) async => true;

  @override
  Future<void> delete(DshClient client, String sessionId) {
    sent = true;
    return receipt.future;
  }
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  test('late delete purges only the retired Host attachment and unblocks release', () async {
    SharedPreferences.setMockInitialValues({});
    final host = FakeWorkspaceHost()..seedSession('s1', 'First', DateTime.now());
    final connection = workspaceHost(host);
    await connection.client.mux.start();
    addTearDown(connection.client.close);
    final backend = _HeldDelete();
    final container = ProviderContainer(
      overrides: [
        activeConnectionProvider.overrideWith((ref) => AsyncData(connection)),
        activeHostProvider.overrideWith(_Host.new),
        readListIdentityProvider.overrideWithValue(null),
        sessionDeletionBackendProvider.overrideWithValue(backend),
        imageSnapshotsProvider.overrideWithValue(_Snapshots()),
      ],
    );
    addTearDown(container.dispose);
    await container.read(sessionsProvider.future);
    await pumpEventQueue();
    final owner = SessionDeletionOwner.capture(container)!;
    addTearDown(owner.close);
    final store = container.read(draftStoreProvider.notifier);
    final oldKey = '${DraftStore.agentPrefix(owner.host.kind.name, owner.host.id)}acp:dsh/s1';
    expect(store.save(oldKey, '', [DraftAttachment(name: 'held', bytes: Uint8List(1))]), isTrue);
    expect(canReleaseDesktopUi(container), isFalse);
    final deleting = container.read(sessionDeletionProvider.notifier).delete(['s1'], owner: owner);
    expect(backend.sent, isTrue);
    (container.read(activeHostProvider.notifier) as _Host).switchHost();
    store.save('s1', 'new host', []);
    backend.receipt.complete();
    expect((await deleting).retired, isTrue);
    final drafts = container.read(draftStoreProvider).drafts;
    expect(drafts.containsKey(oldKey), isFalse);
    expect(drafts['s1']?.text, 'new host');
    expect(canReleaseDesktopUi(container), isTrue);
  });
}
