// Paths belong to the Host, not necessarily the platform running the UI.
final _separator = RegExp(r'[/\\]');
final _trailingSeparators = RegExp(r'[/\\]+$');
final _drive = RegExp(r'^[A-Za-z]:[/\\]');

String? parentFolder(String path) {
  final trimmed = path.replaceFirst(_trailingSeparators, '');
  final cut = trimmed.lastIndexOf(_separator);
  if (cut < 0) return null;
  if (cut == 0 || (cut == 2 && _drive.hasMatch(path))) return path.substring(0, cut + 1);
  return trimmed.substring(0, cut);
}

String folderName(String path) {
  final trimmed = path.replaceFirst(_trailingSeparators, '');
  if (trimmed.isEmpty || (trimmed.length == 2 && _drive.hasMatch(path))) return path;
  return trimmed.substring(trimmed.lastIndexOf(_separator) + 1);
}
