// Sizes as text, without the DOM. Powers of 1024, named as such (KiB, MiB):
// a 19,800,019-byte log is 18.9 MiB, or 19.8 MB.

const KiB = 1024;
const MiB = 1024 * KiB;

/** A measured size: `512 B`, `1.5 KiB`, `2.0 MiB`, one decimal. */
export function formatSize(bytes: number): string {
  if (bytes < KiB) return `${bytes} B`;
  if (bytes < MiB) return `${(bytes / KiB).toFixed(1)} KiB`;
  if (bytes < 1024 * MiB) return `${(bytes / MiB).toFixed(1)} MiB`;
  return `${(bytes / (1024 * MiB)).toFixed(1)} GiB`;
}

/** A declared limit (a file input's `max_size`) as `scarab run --describe`
 * prints it: whole MiB or KiB when it is one, bytes otherwise (`5 MiB`,
 * `512 KiB`, `1000 B`). */
export function formatDeclaredSize(bytes: number): string {
  if (bytes >= MiB && bytes % MiB === 0) return `${bytes / MiB} MiB`;
  if (bytes >= KiB && bytes % KiB === 0) return `${bytes / KiB} KiB`;
  return `${bytes} B`;
}
