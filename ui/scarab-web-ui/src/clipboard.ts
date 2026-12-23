// Copying to the clipboard.

/** Copies `text`. False when it was not copied: browsers offer the clipboard
 *  only on https and localhost, and can refuse a page. The caller then must
 *  not say it was, and leaves the text on the page to select. */
export async function copyText(text: string): Promise<boolean> {
  try {
    // Absent on a page served over plain http, whatever its type says.
    const clipboard = navigator.clipboard as Clipboard | undefined;
    if (!clipboard) return false;
    await clipboard.writeText(text);
    return true;
  } catch {
    return false;
  }
}
