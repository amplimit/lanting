"use client";

/**
 * Widgets: a tile answers one question at a glance and opens a sheet with
 * what is behind it. The agent's settings and memory pages use them; their
 * look is in globals.css (`.tile`, `dialog.sheet`).
 */

import { useEffect, useId, useRef, useState } from "react";
import { Check, ChevronRight, Copy, X, type LucideIcon } from "lucide-react";
import { useTranslations } from "use-intl";

/** Copy a text, and whether it was just copied, for the button (`from`)
 *  to say so. */
export function useCopy(): [boolean, (text: string, from: Element) => Promise<void>] {
  const [copied, setCopied] = useState(false);
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  useEffect(
    () => () => {
      if (timer.current) clearTimeout(timer.current);
    },
    [],
  );
  async function copy(text: string, from: Element) {
    let done = true;
    try {
      await navigator.clipboard.writeText(text);
    } catch {
      // No clipboard on a page over plain http, or no permission: select
      // the text and have the browser copy it. In the open dialog the
      // button is in, as nothing outside it can be selected.
      const ta = document.createElement("textarea");
      ta.value = text;
      ta.style.position = "fixed";
      ta.style.opacity = "0";
      (from.closest("dialog") ?? document.body).appendChild(ta);
      ta.select();
      try {
        done = document.execCommand("copy");
      } catch {
        done = false;
      }
      ta.remove();
    }
    if (!done) return;
    setCopied(true);
    if (timer.current) clearTimeout(timer.current);
    timer.current = setTimeout(() => setCopied(false), 1200);
  }
  return [copied, copy];
}

/** A button that copies `text`, saying so. */
export function CopyButton({ text, label }: { text: string; label: string }) {
  const t = useTranslations("widgets.copy");
  const [copied, copy] = useCopy();
  return (
    <button
      type="button"
      className="copy-button"
      onClick={(e) => void copy(text, e.currentTarget)}
      aria-label={copied ? t("copied") : label}
      title={label}
      data-copied={copied || undefined}
    >
      {copied ? <Check size={14} aria-hidden="true" /> : <Copy size={14} aria-hidden="true" />}
    </button>
  );
}

/** Shell commands to run on the server, one a line, each to copy, and all
 * at once unless `all` is false: lines that are alternatives (update or
 * remove) are not one script to paste. */
export function Commands({ lines, label, all = true }: { lines: string[]; label?: string; all?: boolean }) {
  const t = useTranslations("widgets.copy");
  const [copied, copy] = useCopy();
  return (
    <div className="commands mt-2" role="group" aria-label={label}>
      <ol>
        {lines.map((line, i) => (
          <li key={i}>
            <code>{line}</code>
            <CopyButton text={line} label={t("line")} />
          </li>
        ))}
      </ol>
      {all && (
        <div className="commands-foot">
          <button
            type="button"
            className="copy-button"
            data-copied={copied || undefined}
            onClick={(e) => void copy(lines.join("\n"), e.currentTarget)}
          >
            {copied ? <Check size={14} aria-hidden="true" /> : <Copy size={14} aria-hidden="true" />}
            {copied ? t("copied") : t("all")}
          </button>
        </div>
      )}
    </div>
  );
}

/** How long a fold's height follows what it holds, and how; as `.fold` in globals.css. */
const FOLLOW_MS = 200;
const FOLLOW_EASING = "cubic-bezier(0.2, 0, 0, 1)";
/** After a fold opens or closes, its own transition moves it: so long, nothing else does. */
const TOGGLE_MS = 250;

/**
 * A fold's height following what it holds while it is open: grown or shrunk
 * with a short motion rather than at once. Opening and closing are the
 * `.fold` transition's; a change of width (the window resized) and a fold
 * inside that moves are followed at once, as is everything without motion.
 * `box` is the `.fold`, `content` the one element it holds, inside its
 * clipping child.
 */
export function useFollowedHeight(open: boolean): {
  box: React.RefObject<HTMLDivElement | null>;
  content: React.RefObject<HTMLDivElement | null>;
} {
  const box = useRef<HTMLDivElement>(null);
  const content = useRef<HTMLDivElement>(null);
  const opened = useRef<boolean>(open);
  const toggledAt = useRef<number>(0);
  const moving = useRef<Animation | null>(null);
  useEffect(() => {
    if (opened.current === open) return;
    opened.current = open;
    toggledAt.current = performance.now();
    moving.current?.cancel();
    moving.current = null;
  }, [open]);
  useEffect(() => {
    const outer = box.current;
    const inner = content.current;
    if (!outer || !inner || typeof ResizeObserver === "undefined") return;
    const still = window.matchMedia("(prefers-reduced-motion: reduce)");
    // Layout sizes, as the motion sets them: whole and fractional pixels
    // alike, and not scaled by a transform of a part around the fold.
    const laidOut = (el: Element): { height: number; width: number } => {
      const style = getComputedStyle(el);
      return { height: parseFloat(style.height) || 0, width: parseFloat(style.width) || 0 };
    };
    let { height, width } = laidOut(inner);
    const observer = new ResizeObserver((entries) => {
      const measured = entries[0]?.borderBoxSize?.[0];
      const next = measured ? measured.blockSize : laidOut(inner).height;
      const nextWidth = measured ? measured.inlineSize : laidOut(inner).width;
      const resized = Math.abs(nextWidth - width) >= 0.5;
      const from = moving.current ? laidOut(outer).height : height;
      height = next;
      width = nextWidth;
      moving.current?.cancel();
      moving.current = null;
      if (Math.abs(from - next) < 0.5) return;
      if (!opened.current || still.matches || resized || performance.now() - toggledAt.current < TOGGLE_MS) return;
      const foldInside = inner
        .getAnimations({ subtree: true })
        .some((a) => a.effect instanceof KeyframeEffect && a.effect.target instanceof Element && a.effect.target.matches(".fold"));
      if (foldInside) return;
      const motion = outer.animate([{ height: `${from}px` }, { height: `${next}px` }], {
        duration: FOLLOW_MS,
        easing: FOLLOW_EASING,
      });
      motion.onfinish = () => {
        if (moving.current === motion) moving.current = null;
      };
      moving.current = motion;
    });
    observer.observe(inner);
    return () => {
      observer.disconnect();
      moving.current?.cancel();
      moving.current = null;
    };
  }, []);
  return { box, content };
}

/** A part that opens and closes, under a head that says what it holds. */
export function Fold({
  head,
  aside,
  open: initial = false,
  children,
}: {
  head: React.ReactNode;
  aside?: React.ReactNode;
  open?: boolean;
  children: React.ReactNode;
}) {
  const id = useId();
  const [open, setOpen] = useState(initial);
  const { box, content } = useFollowedHeight(open);
  return (
    <div>
      <div className="flex flex-wrap items-center justify-between gap-x-3 gap-y-1">
        <button
          type="button"
          aria-expanded={open}
          aria-controls={id}
          onClick={() => setOpen(!open)}
          className="flex min-w-0 items-center gap-1.5 rounded py-0.5 text-left"
          style={{ color: "var(--color-body)" }}
        >
          <ChevronRight size={14} className="fold-arrow shrink-0" data-open={open} aria-hidden="true" />
          {head}
        </button>
        {aside}
      </div>
      <div ref={box} id={id} className="fold" data-open={open} inert={!open}>
        <div>
          <div ref={content} className="fold-content">
            {children}
          </div>
        </div>
      </div>
    </div>
  );
}

/** One question, answered at a glance, opening the sheet behind it. */
export function Tile({
  size,
  icon: Icon,
  label,
  pill,
  selected,
  sheet = true,
  onOpen,
  children,
}: {
  size: "s" | "m" | "l";
  icon: LucideIcon;
  label: string;
  pill?: React.ReactNode;
  /** Given, the tile picks what the page shows rather than opening a sheet. */
  selected?: boolean;
  /** Whether it opens a sheet (not a view of the page or another page). */
  sheet?: boolean;
  onOpen: () => void;
  children: React.ReactNode;
}) {
  return (
    <button
      type="button"
      className={size === "s" ? "tile" : `tile tile-${size}`}
      aria-haspopup={sheet && selected === undefined ? "dialog" : undefined}
      aria-pressed={selected}
      onClick={onOpen}
    >
      <span className="tile-head">
        <Icon aria-hidden="true" strokeWidth={1.6} />
        <span className="tile-label">{label}</span>
        {pill}
      </span>
      {children}
    </button>
  );
}

/**
 * A modal dialog over the page, from the bottom on a phone. Its contents
 * load when it first opens and stay, so a draft survives closing it.
 * Escape, the close button and a click beside it close it, and focus goes
 * back to what opened it.
 */
export function Sheet({
  id,
  title,
  icon: Icon,
  open,
  onClose,
  note,
  children,
}: {
  id: string;
  title: string;
  icon: LucideIcon;
  open: boolean;
  onClose: () => void;
  /** The footer's word beside done. */
  note?: React.ReactNode;
  children: React.ReactNode;
}) {
  const t = useTranslations("widgets.sheet");
  const dialog = useRef<HTMLDialogElement>(null);
  const heading = useRef<HTMLHeadingElement>(null);
  const [seen, setSeen] = useState(open);
  if (open && !seen) setSeen(true);
  // A click beside it closes it: one that started there, not a drag out of
  // a field or a textarea's resize handle.
  const pressedOutside = useRef(false);
  useEffect(() => {
    const d = dialog.current;
    if (!d) return;
    if (open && !d.open) {
      d.showModal();
      heading.current?.focus();
    } else if (!open && d.open) {
      d.close();
    }
  }, [open]);
  return (
    <dialog
      ref={dialog}
      id={`sheet-${id}`}
      className="sheet"
      aria-labelledby={`sheet-${id}-title`}
      // Closed by the page (another sheet opened, the address changed):
      // nothing more to do; by Escape: as the close button.
      onClose={() => {
        if (open) onClose();
      }}
      onMouseDown={(e) => {
        pressedOutside.current = e.target === dialog.current;
      }}
      onClick={(e) => {
        if (e.target === dialog.current && pressedOutside.current) onClose();
        pressedOutside.current = false;
      }}
    >
      <div className="sheet-head">
        <Icon aria-hidden="true" strokeWidth={1.6} />
        <h2 id={`sheet-${id}-title`} ref={heading} tabIndex={-1} className="display-h3">
          {title}
        </h2>
        <button type="button" className="sheet-close" aria-label={t("close")} onClick={onClose}>
          <X aria-hidden="true" size={16} strokeWidth={1.8} />
        </button>
      </div>
      <div className="sheet-body">{seen && children}</div>
      <div className="sheet-foot">
        <span className="sheet-foot-note">{note}</span>
        <button type="button" className="btn-primary" onClick={onClose}>
          {t("done")}
        </button>
      </div>
    </dialog>
  );
}
