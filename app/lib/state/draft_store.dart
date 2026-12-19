import 'dart:async';
import 'dart:convert';

import 'package:flutter/foundation.dart' show listEquals;
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:shared_preferences/shared_preferences.dart';

import '../clipboard/binary_text.dart';
import 'attachments.dart';

/// What is in the composer of one conversation and not sent yet.
class ChatDraft {
  const ChatDraft({this.text = '', this.attachments = const [], required this.updatedAt, this.seq = 0});

  final String text;
  final List<DraftAttachment> attachments;
  final DateTime updatedAt;
  final int seq;
}

class DraftState {
  const DraftState({this.drafts = const {}, this.loaded = false});

  /// By session id; `new` is the new-chat screen.
  final Map<String, ChatDraft> drafts;

  /// The saved texts are in (they arrive a moment after launch).
  final bool loaded;

  bool get hasMemoryAttachments => drafts.values.any((draft) => draft.attachments.isNotEmpty);
}

/// Composer drafts per conversation. The text of the latest 30 survives a
/// restart; attachments only live as long as the app.
class DraftStore extends Notifier<DraftState> {
  static const preferenceKey = 'chat_drafts_v1';
  static const limit = 30;
  static const attachmentLimit = 128;
  int _seq = 0;
  int get revision => _seq;

  static String agentPrefix(String kind, String id) => 'agent:$kind.$id:';

  // A failed send may return its only copy to the composer after another edit.
  final _sending = <List<DraftAttachment>>{};
  final _withdrawals = <String, List<DraftAttachment>>{};

  // The Host can remove the only copy. Hold both global and composer space
  // until the receipt arrives, including while another chat is selected.
  void Function()? reserveAttachments(String key, List<DraftAttachment> files) {
    if (_removed(key) || _withdrawals.containsKey(key)) return null;
    _withdrawals[key] = files;
    if (!admits(key, state.drafts[key]?.attachments ?? const [])) {
      _withdrawals.remove(key);
      return null;
    }
    _seq++;
    return () => _withdrawals.remove(key);
  }

  bool restoreReserved(String key) {
    final files = _withdrawals.remove(key)!;
    final draft = state.drafts[key];
    return save(key, draft?.text ?? '', [...?draft?.attachments, ...files]);
  }

  bool admits(String key, List<DraftAttachment> attachments) {
    final pending = _withdrawals[key];
    if (pending != null && attachments.length + pending.length > maxAttachments) return false;
    final held = [
      for (final entry in state.drafts.entries)
        if (entry.key != key) ...entry.value.attachments,
      ...attachments,
      for (final files in _withdrawals.values) ...files,
    ];
    // Reserve pending sends only while their attachments are out of the composer.
    final reserved = _sending.expand((items) => items).toSet()..removeAll(held);
    held.addAll(reserved);
    return held.length <= attachmentLimit && totalAttachmentBytes(held) <= maxMessageBytes;
  }

  // Between clearing a composer and its send completing, only the pending
  // operation can put the draft back. Pickers also hold bytes before save().
  int _activeEdits = 0;
  final _uiTasks = <bool Function()>{};
  bool get canReleaseUi =>
      _activeEdits == 0 && _withdrawals.isEmpty && !state.hasMemoryAttachments && !_uiTasks.any((busy) => busy());

  void Function() watchUiTask(bool Function() busy) {
    _seq++;
    _uiTasks.add(busy);
    return () => _uiTasks.remove(busy);
  }

  Future<T> editing<T>(Future<T> Function() work, {List<DraftAttachment> sending = const []}) async {
    _seq++;
    if (sending.isNotEmpty) _sending.add(sending);
    _activeEdits++;
    try {
      return await work();
    } finally {
      _sending.remove(sending);
      _activeEdits--;
    }
  }

  Timer? _write;
  final _forgotten = <String>{};
  final _removedHosts = <String>{};
  final _removedSessions = <(String, String)>{};

  bool _removed(String key) =>
      _forgotten.contains(key) ||
      _removedHosts.any(key.startsWith) ||
      _removedSessions.any(
        (pair) => key.startsWith(pair.$1) && (key.endsWith(':${pair.$2}') || key.endsWith('/${pair.$2}')),
      );
  Future<void>? _restored;
  // Null once preferences were read; until then, keep even cleared edits.
  Set<String>? _editedBeforeRestore = {};

  @override
  DraftState build() {
    ref.onDispose(() => _write?.cancel());
    _restored = _restore();
    return const DraftState();
  }

  Future<void> _restore() async {
    final restored = <String, ChatDraft>{};
    var readable = false;
    try {
      final prefs = await SharedPreferences.getInstance();
      readable = true;
      final raw = prefs.getString(preferenceKey);
      if (raw != null) {
        // Persisted maps are newest first. Pre-load edits must outrank every restored entry.
        var seq = 0;
        for (final MapEntry(:key, :value) in (jsonDecode(raw) as Map).entries) {
          // A picture pasted as its bytes (#1684) is no one's draft, and put
          // back in the composer it costs the launch: keep what was typed.
          var text = value['t'] as String;
          if (looksLikeBytes(text)) text = typedBeforeBytes(text);
          if (text.isEmpty) continue;
          restored[key as String] = ChatDraft(
            text: text,
            seq: --seq,
            updatedAt: DateTime.fromMillisecondsSinceEpoch(value['at'] as int),
          );
        }
      }
    } catch (_) {
      // No preferences backend (tests) or an unreadable value: start empty.
    }
    if (!ref.mounted) return;
    if (readable) {
      _editedBeforeRestore?.forEach(restored.remove);
      _editedBeforeRestore = null;
    } else {
      _restored = null;
    }
    // Anything typed before the load finished wins.
    state = DraftState(
      drafts: _latest({...restored, ...state.drafts}..removeWhere((key, _) => _removed(key))),
      loaded: true,
    );
  }

  Iterable<MapEntry<String, ChatDraft>> _texts(Map<String, ChatDraft> drafts) {
    final entries = drafts.entries.where((e) => e.value.text.trim().isNotEmpty).toList()
      ..sort((a, b) => b.value.seq.compareTo(a.value.seq));
    return entries.take(limit);
  }

  Map<String, ChatDraft> _latest(Map<String, ChatDraft> drafts) => Map.unmodifiable(
    Map.fromEntries([..._texts(drafts), ...drafts.entries.where((e) => e.value.attachments.isNotEmpty)]),
  );

  /// False refuses a new attachment without displacing an existing draft.
  bool save(String key, String text, List<DraftAttachment> attachments) {
    if (_removed(key)) return false;
    final current = state.drafts[key];
    final changed = !listEquals(current?.attachments ?? const [], attachments);
    if (!changed && (current?.text ?? '') == text) return true;
    if (changed && attachments.isNotEmpty && !admits(key, attachments)) return false;
    _seq++;
    _editedBeforeRestore?.add(key);
    final next = {...state.drafts};
    if (text.isEmpty && attachments.isEmpty) {
      next.remove(key);
    } else {
      next[key] = ChatDraft(
        seq: _seq,
        text: text,
        attachments: List.unmodifiable(attachments),
        updatedAt: DateTime.now(),
      );
    }
    _update(_latest(next));
    return true;
  }

  void _update(Map<String, ChatDraft> drafts) {
    state = DraftState(drafts: drafts, loaded: state.loaded);
    _write?.cancel();
    _write = Timer(const Duration(milliseconds: 400), () => unawaited(flush()));
  }

  void clear(String key) => save(key, '', const []);

  /// A deleted session cannot regain a draft through a late preferences load
  /// or the outgoing chat screen's save-on-selection/dispose callback.
  void forget(String key, {String? agentHost}) {
    // Unscoped drafts belong to the current Host, not a retired deletion owner.
    if (agentHost == null) {
      _forgotten.add(key);
    } else {
      _removedSessions.add((agentHost, key));
    }
    _purge();
  }

  void removeByPrefix(String prefix) {
    _removedHosts.add(prefix);
    _purge();
  }

  void allowHost(String prefix) => _removedHosts.remove(prefix);

  void _purge() {
    _seq++;
    _update(Map.unmodifiable({...state.drafts}..removeWhere((key, _) => _removed(key))));
  }

  /// Writes the texts now (also done 400 ms after the last change).
  Future<void> flush() async {
    await flushForRelease();
  }

  Future<bool> flushForRelease() async {
    _write?.cancel();
    _write = null;
    // Writing before the saved drafts are in would drop them.
    await _restored;
    if (_restored == null) {
      if (!ref.mounted) return false;
      state = DraftState(drafts: state.drafts, loaded: false);
      _restored = _restore();
    }
    await _restored;
    if (!ref.mounted || _editedBeforeRestore != null) return false;
    final snapshot = state;
    final json = jsonEncode({
      for (final MapEntry(:key, :value) in _texts(snapshot.drafts))
        key: {'t': value.text, 'at': value.updatedAt.millisecondsSinceEpoch},
    });
    try {
      final prefs = await SharedPreferences.getInstance();
      return await prefs.setString(preferenceKey, json) && ref.mounted && identical(snapshot, state);
    } on Object {
      return false;
    }
  }
}

final draftStoreProvider = NotifierProvider<DraftStore, DraftState>(DraftStore.new);
