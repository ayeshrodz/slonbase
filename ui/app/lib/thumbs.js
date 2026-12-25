// The thumbnails of a list, asked for a few at a time. Over HTTP/1.1 a browser opens six
// connections to a server: thumbnails on all of them would keep everything else waiting.
import { html, useState, useEffect, useRef } from "./core.js";

const AT_ONCE = 2;
// one that never completes doesn't keep its turn for good
const GIVE_UP = 30_000;
const waiting = new Set();
let out = 0;
let holds = 0;

function next() {
  while (!holds && out < AT_ONCE && waiting.size) {
    const [start] = waiting;
    waiting.delete(start);
    out++;
    start();
  }
}

// No more thumbnails are asked for until the returned function is called; those still waiting
// stay in line.
export function holdThumbs() {
  holds++;
  return () => {
    holds--;
    next();
  };
}

export function Thumb({ src, alt }) {
  const place = useRef(null);
  const turn = useRef(null);
  const [asked, setAsked] = useState(null);

  useEffect(() => {
    let taken = false;
    let timer = null;
    const done = () => {
      if (!taken) return;
      taken = false;
      clearTimeout(timer);
      out--;
      next();
    };
    const start = () => {
      taken = true;
      timer = setTimeout(done, GIVE_UP);
      setAsked(src);
    };
    turn.current = done;
    // in line once it comes into view
    const seen = new IntersectionObserver((entries) => {
      if (!entries.some((e) => e.isIntersecting)) return;
      seen.disconnect();
      waiting.add(start);
      next();
    });
    seen.observe(place.current);
    return () => {
      seen.disconnect();
      waiting.delete(start);
      done();
    };
  }, [src]);

  return asked === src
    ? html`<img ref=${place} class="thumb" src=${src} alt=${alt} onLoad=${() => turn.current()} onError=${() => turn.current()} />`
    : html`<span ref=${place} class="thumb"></span>`;
}
