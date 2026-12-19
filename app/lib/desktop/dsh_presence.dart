// DSH on this computer, as the host tells it (docs/design/desktop.md, GET /dsh-go/v1/dsh):
// whether it is installed, which version, whether it runs. It is optional: everything
// else works without it.

import 'package:dsh_client/dsh_client.dart' show DshOnComputer;
import 'package:flutter/foundation.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';

@immutable
class DshPresence {
  const DshPresence({this.installed = false, this.version, this.running = false, this.probeFailed = false});

  factory DshPresence.fromJson(Map<String, Object?> json) => DshPresence.fromComputer(DshOnComputer.fromJson(json));

  factory DshPresence.fromComputer(DshOnComputer found) => DshPresence(
    installed: found.installed,
    version: found.version,
    running: found.running,
    probeFailed: found.running && !found.usable,
  );

  final bool installed;
  final String? version;
  final bool running;
  final bool probeFailed;

  bool get usable => running && !probeFailed;
  // An installed, stopped Web can be started on demand. A failed probe cannot.
  bool get ready => usable || (installed && !running);
}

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
