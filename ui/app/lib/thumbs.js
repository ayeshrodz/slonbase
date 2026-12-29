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

// A thumbnail whose image is asked for when its turn comes, once it is in view. Without `src`
// (a protected file whose token isn't there yet) it stays a placeholder.
export function Thumb({ src, alt }) {
  const place = useRef(null);
  // the image being shown: the one before stays until a new `src` has its turn
  const [asked, setAsked] = useState(null);

  useEffect(() => {
    if (!src) return;
    let taken = false;
    let asking = false;
    let timer = null;
    const done = () => {
      if (!taken) return;
      taken = false;
      clearTimeout(timer);
      out--;
      next();
    };
    const start = () => {
      seen.disconnect();
      taken = true;
      asking = true;
      timer = setTimeout(() => {
        // one that stalls is dropped, not only passed over: it holds a connection
        const image = place.current;
        if (image?.tagName === "IMG" && !image.complete) {
          image.removeAttribute("src");
          setAsked(null);
        }
        done();
      }, GIVE_UP);
      setAsked({ src, done });
    };
    // in line while it is in view: one scrolled past makes way for those on screen
    const seen = new IntersectionObserver((entries) => {
      if (entries[entries.length - 1].isIntersecting) {
        waiting.add(start);
        next();
      } else waiting.delete(start);
    });
    seen.observe(place.current);
    return () => {
      seen.disconnect();
      waiting.delete(start);
      // (an image left loading goes on holding its connection, past its turn too)
      // eslint-disable-next-line react-hooks/exhaustive-deps -- the element of this moment is meant: the image that took the placeholder's place
      const image = place.current;
      if (asking && image?.tagName === "IMG" && !image.complete) image.removeAttribute("src");
      done();
    };
  }, [src]);

  return asked
    ? html`<img ref=${place} class="thumb" src=${asked.src} alt=${alt} onLoad=${asked.done} onError=${asked.done} />`
    : html`<span ref=${place} class="thumb"></span>`;
}
