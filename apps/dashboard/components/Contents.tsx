"use client";

// The contents of a long settings page or sheet: the sections in the same
// box as it (`section[id][aria-labelledby]`, as shown), by their headings,
// the one being read marked as it scrolls. A column beside the page where
// there is room (`.toc-page` in globals.css), a bar at its top
// otherwise; three sections or more, or nothing.

import { useEffect, useId, useRef, useState } from "react";
import { ChevronDown } from "lucide-react";
import { useTranslations } from "use-intl";

type Entry = { id: string; title: string };

type View = { top: number; height: number; scrolled: number; max: number };

const SECTION = "section[id][aria-labelledby]";
export const FEWEST = 3;
// Room left between what covers the top of the view and a section's top.
const GAP = 16;
// How long the section the address names is kept in place as the page loads.
const LANDING_MS = 10000;
// How long a page that will have contents keeps their room while it loads.
const SETTLE_MS = 5000;
// How far a section may move of itself (rounding) before the reader moved it.
const SLACK = 2;
const SCROLL_KEYS = new Set(["ArrowUp", "ArrowDown", "PageUp", "PageDown", "Home", "End", " "]);

function sectionsIn(box: HTMLElement): HTMLElement[] {
  return [...box.querySelectorAll<HTMLElement>(SECTION)].filter((s) => {
    const outer = s.parentElement?.closest(SECTION);
    return !outer || !box.contains(outer);
  });
}

function headingOf(section: HTMLElement): HTMLElement | null {
  const id = section.getAttribute("aria-labelledby")?.trim().split(/\s+/)[0];
  return id ? document.getElementById(id) : null;
}

function titleOf(section: HTMLElement): string {
  return (section.dataset.toc ?? headingOf(section)?.textContent ?? "").trim();
}

function scrollerOf(el: HTMLElement): HTMLElement | null {
  for (let e: HTMLElement | null = el; e && e !== document.body; e = e.parentElement) {
    const y = getComputedStyle(e).overflowY;
    if (y === "auto" || y === "scroll") return e;
  }
  return null;
}

function hashId(): string {
  const raw = window.location.hash.slice(1);
  try {
    return decodeURIComponent(raw);
  } catch {
    return raw;
  }
}

function same(a: Entry[], b: Entry[]): boolean {
  return a.length === b.length && a.every((e, i) => e.id === b[i].id && e.title === b[i].title);
}

// `reserve`: the page will have contents once it loads, so their bar keeps
// its room meanwhile and what is below it does not move down as it comes.
export function Contents({ reserve = false }: { reserve?: boolean }) {
  const t = useTranslations("widgets.contents");
  const listId = useId();
  const nav = useRef<HTMLElement>(null);
  const toggle = useRef<HTMLButtonElement>(null);
  const jump = useRef<((id: string) => void) | null>(null);
  const [entries, setEntries] = useState<Entry[]>([]);
  const [current, setCurrent] = useState<string | null>(null);
  const [open, setOpen] = useState(false);
  const [settled, setSettled] = useState(!reserve);

  useEffect(() => {
    const el = nav.current;
    const box = el?.parentElement;
    if (!el || !box) return;
    const scroller = scrollerOf(box);
    const reduced = window.matchMedia("(prefers-reduced-motion: reduce)");
    // The section a click or the address chose: marked until the reader
    // scrolls or moves on, even when the page cannot bring it to the top.
    let chosen: string | null = null;
    // The section the address names, kept in place while what is above it
    // loads, until the reader scrolls.
    let landing: { id: string; until: number } | null = null;
    // Where the last placing leaves that section, against the top of the
    // view, and how far it still was from there at the last look: a smooth
    // scroll only ever brings it nearer; the reader moving the page (a
    // scrollbar drag, a focused control brought into view) takes it away.
    let hold: { id: string; spot: number; gap: number } | null = null;
    let frame = 0;
    let relayout = true;
    let moved = false;

    const view = (): View =>
      scroller
        ? {
            top: scroller.getBoundingClientRect().top,
            height: scroller.clientHeight,
            scrolled: scroller.scrollTop,
            max: scroller.scrollHeight - scroller.clientHeight,
          }
        : {
            top: 0,
            height: window.innerHeight,
            scrolled: window.scrollY,
            max: document.documentElement.scrollHeight - window.innerHeight,
          };
    // What the bar covers of the view, the header above it included.
    const covered = (): number => {
      const style = getComputedStyle(el);
      const bar = toggle.current && getComputedStyle(toggle.current).display !== "none";
      return style.position === "sticky" && bar ? (parseFloat(style.top) || 0) + el.offsetHeight : 0;
    };
    const offsetOf = (section: HTMLElement): number => section.getBoundingClientRect().top - view().top;
    const place = (section: HTMLElement, behavior: ScrollBehavior) => {
      const v = view();
      const offset = section.getBoundingClientRect().top - v.top;
      const top = Math.max(0, Math.min(v.max, v.scrolled + offset - covered() - GAP));
      hold = { id: section.id, spot: offset - (top - v.scrolled), gap: Math.abs(top - v.scrolled) };
      if (Math.abs(top - v.scrolled) < 1) return;
      (scroller ?? window).scrollTo({ top, behavior });
    };
    const free = () => {
      landing = null;
      chosen = null;
      hold = null;
    };

    const ro = new ResizeObserver(() => schedule(true));
    // Observed again, an element is reported again: each once.
    const watched = new WeakSet<HTMLElement>();
    const run = () => {
      frame = 0;
      const sections = sectionsIn(box);
      const held = hold && sections.find((s) => s.id === hold?.id);
      // A frame the layout changed in too: the page may have moved it.
      if (moved && held && hold) {
        const gap = Math.abs(offsetOf(held) - hold.spot);
        if (gap > hold.gap + SLACK && !relayout) free();
        else hold.gap = Math.min(hold.gap, gap);
      }
      moved = false;
      if (relayout) {
        relayout = false;
        const list = sections.map((s) => ({ id: s.id, title: titleOf(s) }));
        setEntries((was) => (same(was, list) ? was : list));
        for (const s of sections) {
          if (watched.has(s)) continue;
          watched.add(s);
          ro.observe(s);
        }
        // Not shown (a closed sheet): nothing to measure until it is again.
        if (!box.getClientRects().length) return;
        // Moved by the layout, not the reader: it stays there.
        if (held && hold && hold.gap <= SLACK) hold = { ...hold, spot: offsetOf(held), gap: 0 };
        if (landing && Date.now() > landing.until) landing = null;
        const named = landing && sections.find((s) => s.id === landing?.id);
        if (named) {
          chosen = named.id;
          place(named, "instant");
        }
      }
      if (chosen && sections.some((s) => s.id === chosen)) {
        setCurrent(chosen);
        return;
      }
      // A line below the top of the view: the last section begun above it
      // is the one read. Over the last screenful the line moves down to the
      // bottom, so short sections at the end are marked in turn too.
      const v = view();
      const base = covered() + GAP * 2;
      const tail = Math.min(v.height - base, v.max);
      const progress = tail > 0 ? Math.min(1, Math.max(0, (v.scrolled - (v.max - tail)) / tail)) : 0;
      const line = base + (v.height - base) * progress;
      let here: string | null = sections[0]?.id ?? null;
      for (const s of sections) {
        if (s.getBoundingClientRect().top - v.top <= line) here = s.id;
      }
      setCurrent(here);
    };
    const schedule = (layout: boolean) => {
      relayout ||= layout;
      if (!frame) frame = requestAnimationFrame(run);
    };
    const onScroll = () => {
      moved = true;
      schedule(false);
    };
    const onResize = () => schedule(true);
    const onHash = () => {
      const id = hashId();
      if (!id) return;
      landing = { id, until: Date.now() + LANDING_MS };
      schedule(true);
    };
    // The reader scrolling, or moving on to another part of the page: the
    // page is theirs again.
    const release = (e: Event) => {
      const id = chosen ?? landing?.id;
      if (!id) return;
      if (e instanceof KeyboardEvent && !SCROLL_KEYS.has(e.key)) return;
      const target = e.target instanceof Node ? e.target : null;
      if ((e.type === "keydown" || e.type === "pointerdown" || e.type === "focusin") && target && el.contains(target)) return;
      if (e.type === "focusin" && !(target && box.contains(target) && !document.getElementById(id)?.contains(target))) return;
      free();
      schedule(false);
    };
    // A sheet closed: opened again, it marks what is in view, and the
    // section the address named is not brought back.
    const dialog = el.closest("dialog");
    const onClose = () => {
      free();
      setOpen(false);
      schedule(true);
    };
    jump.current = (id: string) => {
      const section = sectionsIn(box).find((s) => s.id === id);
      if (!section) return;
      landing = null;
      chosen = id;
      setCurrent(id);
      window.history.replaceState(window.history.state, "", `#${encodeURIComponent(id)}`);
      place(section, reduced.matches ? "instant" : "smooth");
      const heading = headingOf(section);
      if (heading) {
        if (!heading.hasAttribute("tabindex")) heading.setAttribute("tabindex", "-1");
        heading.focus({ preventScroll: true });
      }
    };

    const mo = new MutationObserver((records) => {
      if (records.some((r) => !el.contains(r.target))) schedule(true);
    });
    mo.observe(box, { childList: true, subtree: true, characterData: true });
    ro.observe(box);
    (scroller ?? window).addEventListener("scroll", onScroll, { passive: true });
    window.addEventListener("resize", onResize);
    window.addEventListener("hashchange", onHash);
    dialog?.addEventListener("close", onClose);
    const intents = ["wheel", "touchstart", "pointerdown", "keydown", "focusin"] as const;
    for (const type of intents) window.addEventListener(type, release, { capture: true, passive: true });
    onHash();
    schedule(true);
    return () => {
      if (frame) cancelAnimationFrame(frame);
      mo.disconnect();
      ro.disconnect();
      (scroller ?? window).removeEventListener("scroll", onScroll);
      window.removeEventListener("resize", onResize);
      window.removeEventListener("hashchange", onHash);
      dialog?.removeEventListener("close", onClose);
      for (const type of intents) window.removeEventListener(type, release, { capture: true });
      jump.current = null;
    };
  }, []);

  // The bar's list, open: closed by a click beside it, Escape or leaving it.
  useEffect(() => {
    if (!open) return;
    const down = (e: PointerEvent) => {
      if (!(e.target instanceof Node && nav.current?.contains(e.target))) setOpen(false);
    };
    const key = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      // Not the sheet it is in as well.
      e.preventDefault();
      e.stopPropagation();
      setOpen(false);
      toggle.current?.focus();
    };
    document.addEventListener("pointerdown", down);
    document.addEventListener("keydown", key, true);
    return () => {
      document.removeEventListener("pointerdown", down);
      document.removeEventListener("keydown", key, true);
    };
  }, [open]);

  useEffect(() => {
    if (settled) return;
    const timer = window.setTimeout(() => setSettled(true), SETTLE_MS);
    return () => window.clearTimeout(timer);
  }, [settled]);

  const go = (e: React.MouseEvent<HTMLAnchorElement>, id: string) => {
    if (e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
    e.preventDefault();
    setOpen(false);
    jump.current?.(id);
  };
  const here = entries.find((e) => e.id === current);
  const shown = entries.length >= FEWEST;
  // Its room kept, not yet shown: no contents to read or tab to.
  const pending = !shown && !settled;
  return (
    <nav
      ref={nav}
      className="toc"
      aria-label={t("label")}
      hidden={!shown && !pending}
      data-open={open ? "" : undefined}
      data-pending={pending ? "" : undefined}
      onBlur={(e) => {
        if (open && !(e.relatedTarget instanceof Node && e.currentTarget.contains(e.relatedTarget))) setOpen(false);
      }}
    >
      <div className="toc-inner">
        <p className="toc-title" aria-hidden="true">
          {t("label")}
        </p>
        <button
          ref={toggle}
          type="button"
          className="toc-toggle"
          aria-expanded={open}
          aria-controls={listId}
          onClick={() => setOpen((o) => !o)}
        >
          <span className="toc-toggle-label">{t("label")}</span>
          {here && (
            <>
              <span className="toc-toggle-dot" aria-hidden="true">
                ·
              </span>
              <span className="toc-toggle-current">{here.title}</span>
            </>
          )}
          <ChevronDown aria-hidden="true" size={16} strokeWidth={1.8} />
        </button>
        <ol id={listId} className="toc-list">
          {entries.map((e) => (
            <li key={e.id}>
              <a
                href={`#${e.id}`}
                className="toc-link"
                aria-current={e.id === current ? "location" : undefined}
                onClick={(ev) => go(ev, e.id)}
              >
                {e.title}
              </a>
            </li>
          ))}
        </ol>
      </div>
    </nav>
  );
}
