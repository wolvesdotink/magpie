/** Shortest run of shared words that counts as the same phrase. A single
 *  common word ("the") matches by accident too often. */
const MIN_OVERLAP = 2;

function wordKey(word: string): string {
  return word.toLowerCase().replace(/[^\p{L}\p{N}]/gu, '');
}

/** Find where the end of the displayed words continues in `next`. Whisper only
 *  sees the last seconds of speech, so on long dictations the start of the text
 *  drops off and a comparison from the first word finds nothing in common. */
function findOverlap(displayed: string[], next: string[]) {
  const shown = displayed.map(wordKey);
  const incoming = next.map(wordKey);
  let best = { length: 0, shownStart: 0, nextStart: 0 };
  for (let s = 0; s < shown.length; s++) {
    for (let n = 0; n < incoming.length; n++) {
      let length = 0;
      while (
        s + length < shown.length &&
        n + length < incoming.length &&
        shown[s + length] !== '' &&
        shown[s + length] === incoming[n + length]
      ) {
        length++;
      }
      // On equal length prefer the later match: the caption shows the end.
      if (length > 0 && length >= best.length) best = { length, shownStart: s, nextStart: n };
    }
  }
  return best.length >= MIN_OVERLAP ? best : null;
}

/** Decide which words to show for a new partial, and how many of them were
 *  already on screen and should stay still. */
export function captionUpdate(previous: string[], displayed: string[], next: string[]) {
  let common = 0;
  while (common < previous.length && common < next.length && previous[common] === next[common]) {
    common++;
  }
  const displayStart = Math.max(0, previous.length - displayed.length);
  const keptPrefix = common - displayStart;
  const overlap = findOverlap(displayed, next);

  if (common > 0 && keptPrefix >= (overlap?.length ?? 0)) {
    return { words: next.slice(displayStart), keep: keptPrefix };
  }
  if (!overlap) return { words: next, keep: 0 };
  // Keep the caption's left edge where it was, as far as `next` reaches back.
  const start = Math.max(0, overlap.nextStart - overlap.shownStart);
  return { words: next.slice(start), keep: overlap.nextStart + overlap.length - start };
}

/** Index of the first word that still fits when the oldest are dropped.
 *  Always keeps the last word. */
export function firstFittingWord(widths: number[], available: number): number {
  let total = 0;
  for (let i = widths.length - 1; i >= 0; i--) {
    total += widths[i];
    if (total > available) return Math.min(i + 1, widths.length - 1);
  }
  return 0;
}
