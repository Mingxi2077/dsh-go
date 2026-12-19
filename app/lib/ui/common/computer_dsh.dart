import 'package:flutter/material.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';

import '../../l10n/l10n.dart';
import '../../remote/computer/computer_link.dart';
import '../../state/connection_state.dart';
import '../../state/hosts_state.dart';

/// Only an explicit user action may wake a computer's Web.
Future<bool> requireComputerDsh(BuildContext context) async {
  final container = ProviderScope.containerOf(context, listen: false);
  final host = container.read(activeHostProvider);
  if (host.kind != HostKind.computer) return true;
  final link = container.read(hostLinkProvider(host));
  if (link is! ComputerLink) return false;
  try {
    await link.useDsh();
    if (!context.mounted || container.read(activeHostProvider) != host) return false;
    if (link.hasDsh) return true;
    ScaffoldMessenger.of(context).showSnackBar(SnackBar(content: Text(context.l10n.computerNoDshTitle)));
  } catch (error) {
    if (context.mounted && container.read(activeHostProvider) == host) {
      ScaffoldMessenger.of(context).showSnackBar(SnackBar(content: Text(context.l10n.computerDshFailed('$error'))));
    }
  }
  return false;
}
