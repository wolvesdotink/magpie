<script setup lang="ts">
import { ref, watch, onMounted, nextTick } from 'vue';
import { captionUpdate, firstFittingWord } from '@/lib/captions';

// Live-caption pill rendered above the recording pill while the streaming
// worker emits partials. Each call to `text` is the latest cumulative
// partial — usually a prefix-extended version of the previous one. New
// words fade / translate / blur in (staggered), while existing words stay
// put. The pill's `width` is set explicitly in pixels so it can transition
// smoothly to fit the new content rather than snapping.
//
// When the content would push the pill past `max-width`, the oldest words are
// dropped until it fits.
const props = defineProps<{
  text: string;
}>();

const WORD_DURATION_MS = 280;
const WORD_STAGGER_MS = 40;
const WORD_TRANSLATE_Y_PX = 8;
const WORD_BLUR_PX = 2;
const WIDTH_DURATION_MS = 320;
const WIDTH_EASING = 'cubic-bezier(0.22, 1, 0.36, 1)';
const WORD_EASING = 'cubic-bezier(0.22, 1, 0.36, 1)';

const pillRef = ref<HTMLDivElement | null>(null);
const slotRef = ref<HTMLSpanElement | null>(null);
// What's currently rendered in the slot. After an overflow-driven reset,
// this is a suffix of the cumulative whisper output, not the full thing.
let displayedText = '';
// The full cumulative partial from whisper at the time of the last render.
// Diffed against the next incoming `props.text` to compute which words are
// new this update (the only ones to animate, and the candidates kept after
// an overflow reset).
let previousFullText = '';

function getMaxWidthPx(el: HTMLElement): number {
  const computed = parseFloat(getComputedStyle(el).maxWidth);
  return Number.isFinite(computed) ? computed : Number.POSITIVE_INFINITY;
}

function splitWords(s: string): string[] {
  return s.trim().split(/\s+/).filter(Boolean);
}

// Replace `slot` contents with one `<span class="caption-word">` per word.
// `allVisible=true` locks every span at its final state (used on initial
// render, where the pill's overall enter animation handles the fade-in).
function renderWords(slot: HTMLElement, text: string, allVisible: boolean) {
  slot.innerHTML = '';
  const words = splitWords(text);
  words.forEach((w, i) => {
    const span = document.createElement('span');
    span.className = 'caption-word';
    span.textContent = (i === 0 ? '' : ' ') + w;
    if (allVisible) {
      span.style.opacity = '1';
      span.style.transform = 'translateY(0)';
      span.style.filter = 'blur(0)';
    }
    slot.appendChild(span);
  });
}

// Measure the pill's natural width with new content in place, then animate
// the explicit `width` property from the current rendered width to that
// target. `applyContent` mutates the slot inside the measurement step so
// the new content is what gets measured.
function growPillTo(pill: HTMLElement, applyContent: () => void) {
  const startWidth = pill.offsetWidth;

  pill.style.transition = 'none';
  pill.style.width = 'auto';
  applyContent();
  const targetWidth = pill.offsetWidth;

  pill.style.width = `${startWidth}px`;
  void pill.offsetHeight; // force reflow so the from-state actually sticks

  pill.style.transition = `width ${WIDTH_DURATION_MS}ms ${WIDTH_EASING}`;
  pill.style.width = `${targetWidth}px`;
}

// Words 0..keepCount stay static; words from keepCount onward fade /
// translate / blur in with a per-word stagger.
function animateNewWords(slot: HTMLElement, keepCount: number) {
  const spans = slot.querySelectorAll<HTMLSpanElement>('.caption-word');
  spans.forEach((span, i) => {
    if (i < keepCount) {
      span.style.transition = 'none';
      span.style.opacity = '1';
      span.style.transform = 'translateY(0)';
      span.style.filter = 'blur(0)';
      return;
    }
    span.style.transition = 'none';
    span.style.opacity = '0';
    span.style.transform = `translateY(${WORD_TRANSLATE_Y_PX}px)`;
    span.style.filter = `blur(${WORD_BLUR_PX}px)`;
  });
  // Force reflow so the from-state sticks before re-enabling transitions.
  void slot.offsetHeight;
  spans.forEach((span, i) => {
    if (i < keepCount) return;
    const delay = Math.min((i - keepCount) * WORD_STAGGER_MS, 120);
    span.style.transition =
      `opacity ${WORD_DURATION_MS}ms ${WORD_EASING} ${delay}ms,` +
      `transform ${WORD_DURATION_MS}ms ${WORD_EASING} ${delay}ms,` +
      `filter ${WORD_DURATION_MS}ms ${WORD_EASING} ${delay}ms`;
    span.style.opacity = '1';
    span.style.transform = 'translateY(0)';
    span.style.filter = 'blur(0)';
  });
}

onMounted(() => {
  const pill = pillRef.value;
  const slot = slotRef.value;
  if (!pill || !slot) return;

  // Initial render: all words at final state. The pill's own enter
  // animation (driven by OverlayApp's <Transition name="caption">) handles
  // the fade-in; word-level animation kicks in on subsequent updates.
  renderWords(slot, props.text, true);

  // Lock in a numeric `width` so subsequent `growPillTo` has somewhere to
  // animate FROM. Without this, the first growth would snap (auto → px).
  pill.style.width = 'auto';
  pill.style.width = `${pill.offsetWidth}px`;

  displayedText = props.text;
  previousFullText = props.text;
});

watch(
  () => props.text,
  async (newText) => {
    await nextTick();
    const pill = pillRef.value;
    const slot = slotRef.value;
    if (!pill || !slot) return;

    const newFullWords = splitWords(newText);
    const prevFullWords = splitWords(previousFullText);
    const { words: proposedWords, keep } = captionUpdate(
      prevFullWords,
      splitWords(displayedText),
      newFullWords,
    );
    let finalKeep = keep;
    let finalWords = proposedWords;

    growPillTo(pill, () => {
      renderWords(slot, proposedWords.join(' '), false);
      // Inside growPillTo, pill.style.width is "auto" so scrollWidth is the
      // natural width of the new content. If it doesn't fit, read every
      // word's width in one go and drop the oldest ones.
      const overflow = pill.scrollWidth - getMaxWidthPx(pill);
      if (overflow <= 0) return;
      const spans = Array.from(slot.children) as HTMLElement[];
      const widths = spans.map((span) => span.getBoundingClientRect().width);
      const total = widths.reduce((sum, width) => sum + width, 0);
      const first = firstFittingWord(widths, total - overflow);
      spans.slice(0, first).forEach((span) => span.remove());
      if (first > 0) spans[first].textContent = proposedWords[first];
      finalWords = proposedWords.slice(first);
      finalKeep = Math.max(0, finalKeep - first);
    });
    animateNewWords(slot, finalKeep);

    displayedText = finalWords.join(' ');
    previousFullText = newText;
  },
);
</script>

<template>
  <div ref="pillRef" class="partial-caption" dir="auto" :aria-label="text">
    <span ref="slotRef" class="caption-slot"></span>
  </div>
</template>

<style scoped>
.partial-caption {
  display: inline-block;
  max-width: 320px;
  padding: 4px 12px;
  border-radius: 12px;
  background: var(--bg-elevated);
  border: 1px solid var(--border);
  backdrop-filter: blur(20px);
  -webkit-backdrop-filter: blur(20px);
  color: var(--ink-overlay);
  font-size: 11px;
  font-weight: 400;
  line-height: 1.3;
  text-align: center;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: clip;
  will-change: width, opacity, transform, filter;
}

.caption-slot {
  display: inline-block;
}

.caption-word {
  display: inline-block;
  white-space: pre;
  will-change: opacity, transform, filter;
}
</style>
