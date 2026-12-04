import { useCallback, useEffect, useRef, useState } from "react";

/**
 * Discrete slider over a fixed option list — the drag-to-pick sibling of Select.
 * Pointer-capture drag mirrors CompareSlider's divider handle, including the rAF coalescing:
 * raw pointermove fires >100x/s, and committing a state update on every one of them repaints
 * this and the modal's glass backdrop far faster than the screen refreshes, which this WebView
 * build visibly can't keep up with (a momentary dark flash as the backdrop-filter falls behind).
 * We track the latest pointer X in a ref and flush to state at most once per frame instead.
 */
export function Slider<T extends string | number>({
  value,
  options,
  onChange,
  disabled,
  ariaLabel,
}: {
  value: T;
  options: { value: T; label: string }[];
  onChange: (value: T) => void;
  disabled?: boolean;
  ariaLabel?: string;
}) {
  const trackRef = useRef<HTMLDivElement>(null);
  const draggingRef = useRef(false);
  const latestXRef = useRef(0);
  const rafRef = useRef(0);
  const [dragRatio, setDragRatio] = useState<number | null>(null);
  const index = Math.max(
    0,
    options.findIndex((o) => o.value === value)
  );
  const steps = Math.max(1, options.length - 1);

  const setIndex = useCallback(
    (i: number) => {
      const clamped = Math.min(options.length - 1, Math.max(0, i));
      const next = options[clamped];
      if (next && next.value !== value) onChange(next.value);
    },
    [onChange, options, value]
  );

  const flush = useCallback(() => {
    rafRef.current = 0;
    const rect = trackRef.current?.getBoundingClientRect();
    if (!rect || rect.width === 0) return;
    const ratio = Math.min(1, Math.max(0, (latestXRef.current - rect.left) / rect.width));
    setDragRatio(ratio);
    setIndex(Math.round(ratio * steps));
  }, [setIndex, steps]);

  const moveTo = useCallback(
    (clientX: number) => {
      latestXRef.current = clientX;
      if (rafRef.current === 0) rafRef.current = requestAnimationFrame(flush);
    },
    [flush]
  );

  // Cancel any pending frame on unmount so flush never runs after teardown.
  useEffect(
    () => () => {
      if (rafRef.current !== 0) cancelAnimationFrame(rafRef.current);
    },
    []
  );

  const ratio = dragRatio ?? index / steps;
  // Both moving parts ease. While dragging, a short follow smooths the per-frame jumps without
  // lagging the pointer; on release, a click on the track or a label, or an arrow key, the longer
  // one glides to the step. Fill and thumb always share one transition so they move as one.
  const motion = `transform ${dragRatio === null ? "var(--dur-normal)" : "var(--dur-instant)"} var(--ease-out)`;

  return (
    <div>
      <div
        ref={trackRef}
        role="slider"
        aria-label={ariaLabel}
        aria-valuemin={0}
        aria-valuemax={options.length - 1}
        aria-valuenow={index}
        aria-valuetext={options[index]?.label}
        aria-disabled={disabled}
        tabIndex={disabled ? -1 : 0}
        className={[
          "inset-well relative h-1.5 w-full touch-none rounded-full bg-surface-3",
          // Hit area: the visible track is 6px, too thin to land on. An invisible ::before grows
          // the target 10px above and below (26px total) and 8px past each end, so the first and
          // last steps are easy to hit too. Pointer events on a pseudo-element go to the track,
          // so the existing handlers and pointer capture just work. It reaches into the label
          // row, but the labels come later in the DOM and paint on top, so they keep their clicks.
          "before:absolute before:-inset-x-2 before:-inset-y-2.5 before:content-['']",
          disabled ? "opacity-50" : "cursor-pointer",
        ].join(" ")}
        onPointerDown={(e) => {
          if (disabled) return;
          draggingRef.current = true;
          e.currentTarget.setPointerCapture(e.pointerId);
          moveTo(e.clientX);
        }}
        onPointerMove={(e) => {
          if (draggingRef.current) moveTo(e.clientX);
        }}
        onPointerUp={(e) => {
          draggingRef.current = false;
          // Commit a still-pending frame rather than dropping it: a quick click on the track
          // can release before its first frame runs, and cancelling it ignored the click.
          if (rafRef.current !== 0) {
            cancelAnimationFrame(rafRef.current);
            flush();
          }
          setDragRatio(null);
          e.currentTarget.releasePointerCapture(e.pointerId);
        }}
        onPointerCancel={() => {
          draggingRef.current = false;
          setDragRatio(null);
        }}
        onKeyDown={(e) => {
          if (disabled) return;
          if (e.key === "ArrowRight" || e.key === "ArrowUp") {
            e.preventDefault();
            setIndex(index + 1);
          } else if (e.key === "ArrowLeft" || e.key === "ArrowDown") {
            e.preventDefault();
            setIndex(index - 1);
          } else if (e.key === "Home") {
            e.preventDefault();
            setIndex(0);
          } else if (e.key === "End") {
            e.preventDefault();
            setIndex(options.length - 1);
          }
        }}
      >
        {/* Accent fill on the travelled portion (DESIGN.md § Slider, Discrete). Moved, never
            sized: a `width: N%` fill would reintroduce the exact bug the thumb comment below
            describes — width is a layout property, and invalidating layout inside the nested
            backdrop chain each drag frame is what dims the whole screen. So a full-width bar
            slides in from the left inside a rounded, clipping window the size of the track,
            and stays on the compositor with the thumb.
            Slid, not scaled: it used to be `scaleX(ratio)`, which squashes the bar's rounded
            ends along with it, so the left end looked square at low steps and only grew round
            toward the last one. Translated, the bar keeps its true radius; the window's own
            rounding shapes the left end at every step.
            The offset is the same `ratio` as the thumb's rail, so the bar's right edge lands
            exactly on the thumb's centre at every stop: fully clipped at the first (no stray
            nub at the left edge) and flush with the track's end at the last. The clip is a
            child, not the track itself, because the track's ::before hit area must overflow. */}
        <span aria-hidden className="absolute inset-0 overflow-hidden rounded-full">
          <span
            className="absolute inset-0 rounded-full bg-accent"
            style={{
              transform: `translate3d(${(ratio - 1) * 100}%, 0, 0)`,
              transition: motion,
              willChange: "transform",
            }}
          />
        </span>
        {/* Positioned with `transform`, never `left`. `left` is a layout property, and this
            thumb lives inside the modal's `.glass` panel — a backdrop-filter over the
            `.scrim`'s own backdrop-filter. Invalidating layout in there each drag frame makes
            this WebView re-rasterize that nested backdrop chain, which shows up as the whole
            screen dimming while you drag. `transform` + `will-change` keeps the thumb on its
            own compositor layer, so moving it never dirties the backdrop behind it.

            The thumb rides the right edge of a track-sized, invisible rail slid left by
            (1 - ratio) of its own width, which puts the thumb's centre at exactly ratio x the
            track: the same box and the same ratio as the fill, so the two can't disagree. It
            used to be `ratio * trackWidth` in pixels from getBoundingClientRect, which reports
            the width *after* ancestor transforms; measured mid modal scale-in, it came out
            short and a ResizeObserver never re-fires on a transform, so the fill ran past the
            thumb. The rail slides left, never right, because negative overflow doesn't make
            the modal scrollable. */}
        <span
          aria-hidden
          className="pointer-events-none absolute inset-0"
          style={{
            transform: `translate3d(${(ratio - 1) * 100}%, 0, 0)`,
            transition: motion,
            willChange: "transform",
          }}
        >
          <span className="raised absolute right-0 top-1/2 size-4 translate-x-1/2 -translate-y-1/2 rounded-full bg-accent" />
        </span>
      </div>
      {/* Each label is pinned to its own tick, i / (n - 1) of the track: the same fraction the
          thumb and fill use, so a label always sits under the step it names. Equal-width flex
          columns looked equivalent but center label i at (i + 0.5) / n, which matches the tick
          only at the middle and drifts toward the ends, worse the more steps there are. The end
          labels hug the track's edges instead of centering, so they don't overhang it. `left`
          is fine here: labels never move, so it's never invalidated during a drag. The
          invisible spacer gives the row its height, since every label is absolute. */}
      <div className="relative mt-1 text-caption">
        <span aria-hidden className="invisible block px-1">
          &nbsp;
        </span>
        {options.map((o, i) => {
          const first = i === 0;
          const last = i === options.length - 1;
          return (
            <button
              key={String(o.value)}
              type="button"
              disabled={disabled}
              onClick={() => setIndex(i)}
              style={first || last ? undefined : { left: `${(i / steps) * 100}%` }}
              className={[
                "absolute top-0 whitespace-nowrap rounded-badge px-1 disabled:cursor-not-allowed",
                first ? "-left-1" : last ? "-right-1" : "-translate-x-1/2",
                o.value === value ? "text-text" : "text-text-muted hover:text-text",
              ].join(" ")}
            >
              {o.label}
            </button>
          );
        })}
      </div>
    </div>
  );
}
