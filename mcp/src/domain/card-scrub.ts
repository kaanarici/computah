export const STICKY_SENSITIVE_MS = 10 * 60_000;
export const REDACTED_CARD = '[redacted card]';

const CARD_CANDIDATE_RE = /(?<![0-9A-Za-z])(?:\d[\s.-]?){11,}\d(?![0-9A-Za-z])/g;
const ISO_DATE_RE = /(?:19|20)\d{2}[-.](?:0[1-9]|1[0-2])[-.](?:0[1-9]|[12]\d|3[01])/;
const SINGLE_SEP_8X8_RE = /^\d{8}[\s-]\d{8}$/;
const DIGIT_GROUP_RE = /\d+/g;
const IPV4_QUAD_RE = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/;
const CARD_NETWORK_PREFIX_RE = /^(?:[2-6]|8[12]|9792)/;

type Range = readonly [number, number];

type ScrubResult = {
  readonly text: string;
  readonly redacted: boolean;
  readonly matches: number;
};

/** Validates a 12–19 digit payment card number using the Luhn checksum (stripping `[\s.-]` separators). */
export function luhnCheck(raw: string): boolean {
  const digits = raw.replace(/[\s.-]/g, '');
  if (!/^\d{12,19}$/.test(digits)) return false;
  if (/^0+$/.test(digits)) return false;
  let sum = 0;
  let doubleNext = false;
  for (let i = digits.length - 1; i >= 0; i--) {
    let n = digits.charCodeAt(i) - 48;
    if (doubleNext) {
      n *= 2;
      if (n > 9) n -= 9;
    }
    sum += n;
    doubleNext = !doubleNext;
  }
  return sum % 10 === 0;
}

function isIpv4Address(candidate: string): boolean {
  const match = IPV4_QUAD_RE.exec(candidate);
  if (!match) return false;
  return [match[1], match[2], match[3], match[4]].every((part) => Number(part) <= 255);
}

function isLikelyPaymentCard(candidate: string): boolean {
  if (isIpv4Address(candidate)) return false;
  if (ISO_DATE_RE.test(candidate)) return false;
  const digits = candidate.replace(/[\s.-]/g, '');
  if (digits.length < 12 || digits.length > 19) return false;
  if (!CARD_NETWORK_PREFIX_RE.test(digits)) return false;
  if (candidate.length - digits.length === 1 && !SINGLE_SEP_8X8_RE.test(candidate)) return false;
  return luhnCheck(digits);
}

function mergeRanges(ranges: readonly Range[]): Range[] {
  const sorted = [...ranges].sort((a, b) => a[0] - b[0]);
  const out: [number, number][] = [];
  for (const [start, end] of sorted) {
    const last = out.at(-1);
    if (last && start <= last[1]) last[1] = Math.max(last[1], end);
    else out.push([start, end]);
  }
  return out;
}

function cardWindows(candidate: string): Range[] {
  const groups = [...candidate.matchAll(DIGIT_GROUP_RE)].map((m): Range => [m.index, m.index + m[0].length]);
  const windows: Range[] = [];
  for (let i = 0; i < groups.length; i++) {
    let digits = 0;
    for (let j = i; j < groups.length; j++) {
      digits += groups[j]![1] - groups[j]![0];
      if (digits > 19) break;
      const range: Range = [groups[i]![0], groups[j]![1]];
      if (digits >= 12 && isLikelyPaymentCard(candidate.slice(range[0], range[1]))) windows.push(range);
    }
  }
  return mergeRanges(windows);
}

/**
 * Scrubs 12–19 digit Luhn payment card numbers from text output and arms a 10-minute screenshot
 * pause whenever a card number is observed so screenshots never capture exposed payment details.
 */
export class CardScrubber {
  readonly #now: () => number;
  #screenshotPausedUntil = 0;

  constructor(now: () => number = Date.now) {
    this.#now = now;
  }

  isScreenshotPaused(): boolean {
    return this.#now() < this.#screenshotPausedUntil;
  }

  armScreenshotPause(): void {
    this.#screenshotPausedUntil = Math.max(this.#screenshotPausedUntil, this.#now() + STICKY_SENSITIVE_MS);
  }

  scrubText(text: string, armLatch = true): ScrubResult {
    if (!text) return { text, redacted: false, matches: 0 };
    let matches = 0;
    CARD_CANDIDATE_RE.lastIndex = 0;
    const out = text.replace(CARD_CANDIDATE_RE, (candidate) => {
      const windows = cardWindows(candidate);
      if (windows.length === 0) return candidate;
      matches += windows.length;
      let redacted = '';
      let cursor = 0;
      for (const [start, end] of windows) {
        redacted += `${candidate.slice(cursor, start)}${REDACTED_CARD}`;
        cursor = end;
      }
      return redacted + candidate.slice(cursor);
    });
    if (matches > 0 && armLatch) this.armScreenshotPause();
    return { text: out, redacted: matches > 0, matches };
  }

  scrub(text: string, armLatch = true): string {
    return this.scrubText(text, armLatch).text;
  }
}
