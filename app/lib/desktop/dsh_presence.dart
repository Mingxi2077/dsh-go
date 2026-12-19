// DSH on this computer, as the host tells it (docs/design/desktop.md, GET /dsh-go/v1/dsh):
// whether it is installed, which version, whether it runs. It is optional: everything
// else works without it.

import 'package:dsh_client/dsh_client.dart' show DshOnComputer;
import 'package:flutter/foundation.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';

import '../state/connection_state.dart';
import '../state/hosts_state.dart';

@immutable
class DshPresence {
  const DshPresence({this.installed = false, this.version, this.running = false, this.probeFailed = false});

  factory DshPresence.fromJson(Map<String, Object?> json) {
    final seen = DshOnComputer.fromJson(json);
    return DshPresence(
      installed: seen.installed,
      version: seen.version,
      running: seen.running,
      probeFailed: seen.running && !seen.usable,
    );
  }

  final bool installed;
  final String? version;
  final bool running;
  final bool probeFailed;

  bool get usable => running && !probeFailed;
  bool get ready => usable || (installed && !running);
}

/// The local presence poll reports process state only. The link also verifies login.
final dshReadinessProvider = Provider.autoDispose<DshPresence?>((ref) {
  final seen = ref.watch(dshPresenceProvider).value;
  if (seen == null || !seen.usable || !ref.watch(defaultHostProvider).isThisComputer) return seen;
  final connection = ref.watch(remoteConnectionProvider(HostRef.thisComputer));
  if (connection.isLoading || (!connection.hasError && connection.value == null) || connection.value?.hasDsh == true) return seen;
  return DshPresence(installed: seen.installed, version: seen.version, running: true, probeFailed: true);
});

abstract class DshPresenceController extends AsyncNotifier<DshPresence?> {
  /// `{"action":"start"}`: finds it and starts it (or uses the one running).
  Future<void> start();

  /// `{"action":"install"}`.
  Future<void> install();
}

/// The desktop app gives the real one, reading the host; elsewhere nothing is known.
final dshPresenceProvider = AsyncNotifierProvider<DshPresenceController, DshPresence?>(_Unknown.new);

class _Unknown extends DshPresenceController {
  @override
  Future<DshPresence?> build() async => null;

  @override
  Future<void> start() async {}

  @override
  Future<void> install() async {}
}
