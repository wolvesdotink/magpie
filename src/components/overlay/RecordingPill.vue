<script setup lang="ts">
import { ref, watch, onMounted, onUnmounted, useTemplateRef } from 'vue';
import type { UnlistenFn } from '@tauri-apps/api/event';
import { onAudioAmplitude } from '@/lib/events';

const props = defineProps<{
  /** Increments each time recording restarts. Drives the label-swap timer
   *  reset (the parent owns the value; we just react to changes). */
  generation: number;
}>();

// ── Label → wave-bars swap ──
// Recording starts with the "Recording" word visible, then crossfades to the
// wave-bar visualizer after 1.4 s so the user gets one clear acknowledgment
// before the animation takes over.
const showLabel = ref(true);
let recTimer: ReturnType<typeof setTimeout> | null = null;

watch(
  () => props.generation,
  () => {
    if (recTimer) clearTimeout(recTimer);
    showLabel.value = true;
    recTimer = setTimeout(() => {
      showLabel.value = false;
    }, 1400);
  },
  { immediate: true },
);

// ── Voice-driven wave bars ──
// Written straight to the elements: this runs for every frame of a recording,
// and `scaleY` moves the bars without a Vue render or a layout pass.
const barRefs = useTemplateRef<HTMLDivElement[]>('bars');

// 9 bars — asymmetric bell-curve for organic, natural feel
const barWeights = [0.3, 0.55, 0.78, 0.92, 1.0, 0.88, 0.68, 0.45, 0.25];
const MIN_SCALE = 0.1;
const MAX_HEIGHT = 24;
const FRAME_MS = 1000 / 60;

let amplitude = 0;
let smoothAmplitude = 0;
let elapsed = 0;
let lastFrame = 0;
let animationFrame: number | null = null;

function drawBars(now: number) {
  // Count in 60 Hz frames so the motion has the same speed on a 120 Hz display.
  const frames = lastFrame ? Math.min((now - lastFrame) / FRAME_MS, 6) : 1;
  lastFrame = now;
  // Lerp toward target amplitude — 0.15 = smooth but responsive
  smoothAmplitude += (amplitude - smoothAmplitude) * (1 - Math.pow(0.85, frames));
  elapsed += 0.018 * frames;

  barRefs.value?.forEach((bar, i) => {
    // Overlapping sine waves at different frequencies so each bar dances
    // slightly differently. They contribute more while the user is speaking.
    const noise =
      Math.sin(elapsed * (1.8 + i * 0.4) + i * 1.1) * Math.cos(elapsed * (0.7 + i * 0.2) + i * 0.5);
    const level = Math.min(
      1,
      Math.max(
        MIN_SCALE,
        MIN_SCALE + smoothAmplitude * (1 - MIN_SCALE) + noise * (0.04 + smoothAmplitude * 0.18),
      ),
    );
    const height = Math.max(2, barWeights[i] * level * MAX_HEIGHT);
    bar.style.transform = `scaleY(${(height / MAX_HEIGHT).toFixed(3)})`;
  });
  animationFrame = requestAnimationFrame(drawBars);
}

function stopBars() {
  if (animationFrame !== null) cancelAnimationFrame(animationFrame);
  animationFrame = null;
  lastFrame = 0;
}

// The bars are invisible while the label shows, so don't animate them then.
watch(showLabel, (labelVisible) => {
  stopBars();
  if (!labelVisible) animationFrame = requestAnimationFrame(drawBars);
});

// Only the overlay subscribes. Tauri skips windows without a listener, so the
// 20 updates per second don't wake the other webviews.
let unlisten: UnlistenFn | null = null;
let unmounted = false;
onMounted(async () => {
  const stop = await onAudioAmplitude((data) => {
    amplitude = data.amplitude;
  });
  if (unmounted) stop();
  else unlisten = stop;
});

onUnmounted(() => {
  if (recTimer) clearTimeout(recTimer);
  stopBars();
  unmounted = true;
  unlisten?.();
});
</script>

<template>
  <div class="pill recording">
    <div class="dot-wrap">
      <div class="pulse-dot" />
      <div class="sonar-ring" />
      <div class="sonar-ring delay" />
    </div>
    <div class="content-swap">
      <span class="label swap-item" :class="{ active: showLabel }">Recording</span>
      <div class="wave-bars swap-item" :class="{ active: !showLabel }">
        <div
          v-for="(_, i) in barWeights"
          :key="i"
          ref="bars"
          class="wave-bar"
          :style="{ '--i': i }"
        />
      </div>
    </div>
  </div>
</template>

<style scoped>
.pill {
  display: flex;
  align-items: center;
  gap: 7px;
  padding: 6px 14px;
  border-radius: 18px;
  background: var(--bg-elevated);
  border: 1px solid var(--border);
  backdrop-filter: blur(20px);
  -webkit-backdrop-filter: blur(20px);
  font-size: 12px;
  font-weight: 500;
  white-space: nowrap;
}

.pill.recording {
  color: var(--recording);
  border-color: color-mix(in srgb, var(--recording) 30%, transparent);
  position: relative;
}

/* The glow is drawn once and faded with `opacity`. Animating `box-shadow`
   itself repaints the pill for every frame. */
.pill.recording::after {
  content: '';
  position: absolute;
  inset: -1px;
  border-radius: inherit;
  pointer-events: none;
  box-shadow:
    0 0 0 2px color-mix(in srgb, var(--recording) 6%, transparent),
    0 0 12px color-mix(in srgb, var(--recording) 15%, transparent);
  animation: glow-pulse 2s ease-in-out infinite;
}

@keyframes glow-pulse {
  0%,
  100% {
    opacity: 0.3;
  }
  50% {
    opacity: 1;
  }
}

/* ---- Dot with sonar rings ---- */
.dot-wrap {
  position: relative;
  width: 8px;
  height: 8px;
  flex-shrink: 0;
}

.pulse-dot {
  position: relative;
  z-index: 1;
  width: 8px;
  height: 8px;
  border-radius: 50%;
  background: var(--recording);
  animation: dot-pulse 1.4s ease-in-out infinite;
}

@keyframes dot-pulse {
  0%,
  100% {
    opacity: 1;
    transform: scale(1);
  }
  50% {
    opacity: 0.5;
    transform: scale(0.85);
  }
}

.sonar-ring {
  position: absolute;
  top: 50%;
  left: 50%;
  width: 8px;
  height: 8px;
  margin: -4px 0 0 -4px;
  border-radius: 50%;
  border: 1.5px solid var(--recording);
  opacity: 0;
  animation: sonar 2.2s cubic-bezier(0.2, 0, 0.3, 1) infinite;
}

.sonar-ring.delay {
  animation-delay: 0.8s;
}

@keyframes sonar {
  0% {
    opacity: 0.6;
    transform: scale(1);
  }
  100% {
    opacity: 0;
    transform: scale(3.5);
  }
}

/* ---- Label / wave-bars swap ---- */
.label {
  position: relative;
}

.content-swap {
  display: grid;
  align-items: center;
  min-height: 14px;
}

.swap-item {
  grid-area: 1 / 1;
  opacity: 0;
  transform: translateY(3px);
  transition:
    opacity 0.4s cubic-bezier(0.4, 0, 0.2, 1),
    transform 0.4s cubic-bezier(0.4, 0, 0.2, 1);
}

.swap-item.active {
  opacity: 1;
  transform: translateY(0);
}

.wave-bars {
  display: flex;
  align-items: center;
  justify-content: center;
  gap: 2.5px;
  height: 14px;
  padding: 0 8px;
}

.wave-bar {
  width: 2.5px;
  height: 24px;
  flex-shrink: 0;
  border-radius: 2px;
  background: linear-gradient(
    to top,
    var(--recording),
    color-mix(in oklch, var(--recording) 65%, #ffb8a8)
  );
  transform: scaleY(0.083);
  will-change: transform;
  animation: bar-breathe 2.8s ease-in-out calc(var(--i, 0) * 0.18s) infinite;
}

@keyframes bar-breathe {
  0%,
  100% {
    opacity: 1;
  }
  50% {
    opacity: 0.6;
  }
}
</style>
