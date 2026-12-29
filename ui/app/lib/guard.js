// Unsaved edits: the pages and editors that hold some say so (`useUnsaved`), and going to
// another page, closing an editor, signing out or closing the tab asks before they are lost.
import { useLayoutEffect, useRef, setBlocker } from "./core.js";
import { confirmDialog } from "./ui.js";

const holders = new Set();

const unsaved = (holder) => !holder.released && (typeof holder.dirty === "function" ? holder.dirty() : !!holder.dirty);

// `dirty`: whether there are edits now; `leaves(path)`: whether going to `path` drops them.
// The holder returned is set `released` once its edits are saved or given up, so that what
// follows at once doesn't ask.
export function useUnsaved(dirty, leaves = () => false) {
  const holder = useRef({ released: false }).current;
  holder.dirty = dirty;
  holder.leaves = leaves;
  useLayoutEffect(() => {
    holders.add(holder);
    return () => holders.delete(holder);
  }, [holder]);
  return holder;
}

export const hasUnsaved = () => [...holders].some(unsaved);

export function releaseAll() {
  holders.forEach((holder) => (holder.released = true));
}

// one question at a time
let asking = false;

// whether what is held may be dropped: asked only when there is something
export async function mayDrop(held, message = "What you changed here isn't saved yet.") {
  const changed = held.filter(unsaved);
  if (!changed.length) return true;
  if (asking) return false;
  asking = true;
  const ok = await confirmDialog({ title: "Discard unsaved changes?", message, confirm: "Discard changes", cancel: "Keep editing", danger: true, focusCancel: true });
  asking = false;
  if (ok) changed.forEach((holder) => (holder.released = true));
  return ok;
}

export const mayDropAll = () => mayDrop([...holders]);

setBlocker((path) => {
  const held = [...holders].filter((holder) => unsaved(holder) && holder.leaves(path));
  return held.length ? mayDrop(held) : null;
});

window.addEventListener("beforeunload", (e) => {
  if (!hasUnsaved()) return;
  e.preventDefault();
  e.returnValue = "";
});
