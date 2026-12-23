// JSON that keeps integers JavaScript can't hold exactly (`bigint` columns, ids inside JSON
// values): they are read as `BigInteger`s, which show their digits and are written back as
// the numbers they were.

// tells a BigInteger apart from a string while JSON is read or written
const MARK = `\uE000${Math.random().toString(36).slice(2)}:`;
const marked = new RegExp(`"${MARK}(-?\\d+)"`, "g");

export class BigInteger {
  constructor(digits) {
    this.digits = digits;
  }
  toString() {
    return this.digits;
  }
  // (only for sorting and charts: not exact)
  valueOf() {
    return Number(this.digits);
  }
  toJSON() {
    return MARK + this.digits;
  }
}

// a string (left alone) or a number
const token = /"[^"\\]*(?:\\.[^"\\]*)*"|-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?/g;

export function parse(text) {
  // (every integer that isn't safe has 16 digits or more)
  if (!/\d{16}/.test(text)) return JSON.parse(text);
  // checked first, so that text which isn't JSON doesn't become it by the replacing
  JSON.parse(text);
  const kept = text.replace(token, (found) => (/^-?\d+$/.test(found) && !Number.isSafeInteger(Number(found)) ? `"${MARK}${found}"` : found));
  return JSON.parse(kept, (_, value) => (typeof value === "string" && value.startsWith(MARK) ? new BigInteger(value.slice(MARK.length)) : value));
}

export const stringify = (value, replacer, space) => {
  const text = JSON.stringify(value, replacer, space);
  return text === undefined ? text : text.replace(marked, "$1");
};

// a copy that keeps them
export const clone = (value) => parse(stringify(value));
