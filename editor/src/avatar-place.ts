// SPDX-License-Identifier: Apache-2.0
// Slide coordinates, independent of the preview window's scale.
export type StageSize = { width: number; height: number };
export type Frame = StageSize & { x: number; y: number };
export type Alignment = "Left" | "Center" | "Right";
export const sizes = { "Full height": 100, Medium: 72, "Half height": 50, Corner: 36 } as const;
const ratio = 960 / 1192;
const clamp = (n: number, max: number) => Math.max(0, Math.min(n, max));

export function frameOf({ x, y, width, height }: Frame): Frame {
  return { x, y, width, height };
}

export function sameFrame(a: Frame, b: Frame): boolean {
  return a.x === b.x && a.y === b.y && a.width === b.width && a.height === b.height;
}

export function inside(frame: Frame, stage: StageSize): boolean {
  return Object.values(frameOf(frame)).every(Number.isFinite) && frame.width > 0 && frame.height > 0 &&
    frame.x >= 0 && frame.y >= 0 && frame.x + frame.width <= stage.width && frame.y + frame.height <= stage.height;
}

export function moveFrame(stage: StageSize, frame: Frame, x: number, y: number): Frame {
  const width = Math.max(1, Math.min(stage.width, frame.width));
  const height = Math.max(1, Math.min(stage.height, frame.height));
  return { x: clamp(Math.round(x), stage.width - width), y: clamp(Math.round(y), stage.height - height), width, height };
}

export function maxHeight(stage: StageSize): number {
  return Math.max(1, Math.min(stage.height, Math.round(stage.width / ratio)));
}

export function dimensions(stage: StageSize, pixels: number): StageSize {
  const height = Math.max(1, Math.min(maxHeight(stage), Math.round(pixels)));
  return { width: Math.min(stage.width, Math.max(1, Math.round(height * ratio))), height };
}

export function alignedX(stage: StageSize, width: number, side: Alignment): number {
  const space = stage.width - width;
  const inset = Math.min(Math.round(stage.width * 0.04), Math.floor(space / 2));
  return side === "Center" ? Math.round(space / 2) : side === "Left" ? inset : space - inset;
}

export function preset(stage: StageSize, size: keyof typeof sizes, side: Alignment): Frame {
  const { width, height } = dimensions(stage, stage.height * sizes[size] / 100);
  return { width, height, x: alignedX(stage, width, side), y: stage.height - height };
}

// Preserve the chosen edge or midpoint and keep the feet of the frame stationary.
export function resizeFrame(stage: StageSize, old: Frame, pixels: number, align?: Alignment): Frame {
  const box = dimensions(stage, pixels);
  const x = align ? alignedX(stage, box.width, align) : old.x + (old.width - box.width) / 2;
  return moveFrame(stage, { ...old, ...box }, x, old.y + old.height - box.height);
}
