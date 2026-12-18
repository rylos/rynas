// The filter box's own forms, besides the fuzzy filter: "]name" a subfolder to go into,
// "/expr/" a regular expression, a pattern with * or ? (*.mkv), "=1+2" a sum to work out,
// "tag:name" the items with that tag (or color label).

import { fuzzy } from "./fuzzy.js";
import { matcher } from "./select.js";
import { isDirLike } from "./format.js";

/**
 * What the filter's text asks for: `{match(e) → {score, positions} | null}` for the items it
 * keeps, `{bad: true}` for a regular expression that does not compile, `{calc: number | null}`
 * for a sum (it filters nothing), `jump` on "]name" (Enter goes into the first folder shown).
 * null: the fuzzy filter.
 */
export function filterForm(q) {
  if (q.startsWith("=")) return { calc: calc(q.slice(1)) };
  if (q.startsWith("]")) {
    const rest = q.slice(1).trim();
    return { jump: true, match: (e) => (isDirLike(e) ? (rest ? fuzzy(rest, e.name) : { score: 0, positions: [] }) : null) };
  }
  if (/^tag:/i.test(q)) {
    const want = q.slice(4).trim().toLowerCase();
    return {
      match: (e) => {
        const tags = e.marks?.tags || [];
        return (want ? tags.some((t) => t.toLowerCase().startsWith(want)) : tags.length) ? { score: 0, positions: [] } : null;
      },
    };
  }
  if (q.length > 2 && q.startsWith("/") && q.endsWith("/")) {
    let re;
    try {
      re = new RegExp(q.slice(1, -1), "i");
    } catch {
      return { bad: true };
    }
    return {
      match: (e) => {
        const m = re.exec(e.name);
        return m ? { score: 0, positions: Array.from({ length: m[0].length }, (_, k) => m.index + k) } : null;
      },
    };
  }
  if (/[*?]/.test(q)) {
    const test = matcher(q, false);
    return test && { match: (e) => (test(e.name) ? { score: 0, positions: [] } : null) };
  }
  return null;
}

/**
 * A sum written in the filter: + − × ÷ % ^ and brackets, a comma or a dot for decimals; null
 * if it is not one. A small recursive descent parser: nothing is ever evaluated as code.
 */
export function calc(src) {
  const s = src.replace(/\s+/g, "").replace(/,/g, ".").replace(/[x×]/g, "*").replace(/÷/g, "/").replace(/−/g, "-");
  if (!s || s.length > 200) return null;
  let i = 0;
  let depth = 0;
  const fail = () => {
    throw new Error("calc");
  };
  const num = () => {
    const m = /^(\d+\.?\d*|\.\d+)(e[+-]?\d+)?/i.exec(s.slice(i));
    if (!m) fail();
    i += m[0].length;
    return parseFloat(m[0]);
  };
  const atom = () => {
    if (s[i] === "-") return i++, -atom();
    if (s[i] === "+") return i++, atom();
    if (s[i] === "(") {
      if (++depth > 50) fail();
      i++;
      const v = sum();
      if (s[i++] !== ")") fail();
      depth--;
      return v;
    }
    return num();
  };
  const power = () => {
    const b = atom();
    if (s[i] === "^") return i++, b ** power();
    return b;
  };
  const product = () => {
    let v = power();
    while (s[i] === "*" || s[i] === "/" || s[i] === "%") {
      const op = s[i++];
      const r = power();
      v = op === "*" ? v * r : op === "/" ? v / r : v % r;
    }
    return v;
  };
  const sum = () => {
    let v = product();
    while (s[i] === "+" || s[i] === "-") v = s[i++] === "+" ? v + product() : v - product();
    return v;
  };
  try {
    const v = sum();
    return i === s.length && Number.isFinite(v) ? v : null;
  } catch {
    return null;
  }
}
