// Synchronous file I/O keeps the live-session permission check and publication
// in one event-loop segment. Only paths already authorized by the Hub reach here.
import { randomUUID } from 'node:crypto';
import { closeSync, lstatSync, openSync, readFileSync, realpathSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { dirname, isAbsolute, join, relative, sep } from 'node:path';

export const readInstructionFile = path => readFileSync(path, 'utf8');

export function writeInstructionFile(path, text, cwd = dirname(path)) {
  let file = lstatSync(path, { throwIfNoEntry: false });
  if (file?.isSymbolicLink()) {
    // Compare resolved paths so a linked directory cannot redirect publication.
    const target = realpathSync.native(path);
    const local = relative(realpathSync.native(cwd), target);
    if (isAbsolute(local) || local === '..' || local.startsWith(`..${sep}`)) {
      throw new Error('Instruction symlink target is outside the authorized workspace.');
    }
    path = target;
    file = lstatSync(path);
    if (!file.isFile()) throw new Error('Instruction symlink target is not a regular file.');
  }
  const mode = file ? file.mode & 0o777 : 0o600;
  const temporary = join(dirname(path), `.dsh-go-instruction-${randomUUID()}.tmp`);
  // The existing parent is required. Exclusive creation owns exactly this file.
  let fd = openSync(temporary, 'wx', mode);
  try {
    writeFileSync(fd, text, 'utf8');
    closeSync(fd); fd = undefined;
    renameSync(temporary, path);
  } finally {
    try { if (fd !== undefined) closeSync(fd); }
    finally { rmSync(temporary, { force: true }); }
  }
}
