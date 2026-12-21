export const ALL_WEEKDAYS = [1, 2, 3, 4, 5, 6, 7] as const;

const WEEKDAY_SET = new Set<number>(ALL_WEEKDAYS);

export function normalizeWeekdays(days?: number[] | null): number[] {
  if (!Array.isArray(days) || days.length === 0) {
    return [...ALL_WEEKDAYS];
  }
  return [...new Set(days.filter((d) => WEEKDAY_SET.has(Number(d))).map(Number))].sort((a, b) => a - b);
}

export function isAllWeekdays(days?: number[] | null): boolean {
  return normalizeWeekdays(days).length === 7;
}

/** labels 长度为 7，下标 0=周一 */
export function formatWeekdayRange(days: number[] | undefined, labels: string[], allLabel = ''): string {
  const n = normalizeWeekdays(days);
  if (n.length === 7) return allLabel;
  const ranges: string[] = [];
  let i = 0;
  while (i < n.length) {
    let j = i;
    while (j + 1 < n.length && n[j + 1] === n[j] + 1) j += 1;
    const left = labels[n[i] - 1] || String(n[i]);
    const right = labels[n[j] - 1] || String(n[j]);
    ranges.push(j > i ? `${left}–${right}` : left);
    i = j + 1;
  }
  return ranges.join('、');
}

function nextWeekday(day: number): number {
  return day === 7 ? 1 : day + 1;
}

export type TimeOverlapInterval = {
  start: number;
  end: number;
  day: number;
  index: number;
};

/** 跨天窗口拆成当日后半夜 + 次日凌晨，次日片段记到起始日的下一天 */
export function expandTimeMultiplierIntervals(
  startMin: number,
  endMin: number,
  days: number[],
  index: number,
): TimeOverlapInterval[] {
  const out: TimeOverlapInterval[] = [];
  const wd = days.length ? days : [...ALL_WEEKDAYS];
  if (startMin > endMin) {
    for (const d of wd) {
      out.push({ start: startMin, end: 1440, day: d, index });
      out.push({ start: 0, end: endMin, day: nextWeekday(d), index });
    }
  } else {
    for (const d of wd) {
      out.push({ start: startMin, end: endMin, day: d, index });
    }
  }
  return out;
}

export function isAllDayMultiplier(item: { all_day?: boolean } | null | undefined): boolean {
  return !!item?.all_day;
}

/** 两条全天规则覆盖同一星期则冲突；全天与时段允许同日并存（时段优先） */
export function findOverlappingAllDayDays(
  items: { all_day?: boolean; days?: number[] }[],
): { a: number; b: number; day: number } | null {
  const allDay = items
    .map((item, index) => ({ index, days: isAllDayMultiplier(item) ? normalizeWeekdays(item.days) : [] }))
    .filter((row) => row.days.length > 0);
  for (let i = 0; i < allDay.length; i++) {
    for (let j = i + 1; j < allDay.length; j++) {
      const day = allDay[i].days.find((d) => allDay[j].days.includes(d));
      if (day != null) {
        return { a: allDay[i].index, b: allDay[j].index, day };
      }
    }
  }
  return null;
}

export function findOverlappingTimeMultipliers(
  intervals: TimeOverlapInterval[],
): TimeOverlapInterval[] | null {
  for (let a = 0; a < intervals.length; a++) {
    for (let b = a + 1; b < intervals.length; b++) {
      const intA = intervals[a];
      const intB = intervals[b];
      if (intA.index === intB.index || intA.day !== intB.day) continue;
      if (Math.max(intA.start, intB.start) < Math.min(intA.end, intB.end)) {
        return [intA, intB];
      }
    }
  }
  return null;
}

export type TimeMultiplierRule = {
  start?: unknown;
  end?: unknown;
  multiplier?: number;
  days?: number[];
  all_day?: boolean;
};

export const TIME_MULTIPLIER_SCHEMA_VERSION = 2;

const TIME_MULTIPLIER_CONFIG_KEYS = [
  'enable_time_multipliers', 'invert_time_multipliers', 'invert_remainder_multiplier',
  'time_multipliers', 'time_multiplier_schema_version',
] as const;

export function billingEditorHeaders(revision?: string): Record<string, string> {
  return {
    'X-Billing-Editor-Protocol': String(TIME_MULTIPLIER_SCHEMA_VERSION),
    ...(revision === undefined ? {} : { 'X-Billing-Rule-Revision': revision }),
  };
}

export function existingBillingRuleHeaders(revision: unknown): Record<string, string> | null {
  return typeof revision === 'string' && /^[0-9a-f]{64}$/.test(revision)
    ? billingEditorHeaders(revision)
    : null;
}

export function timeMultiplierConfigFields(ext: Record<string, unknown>): Record<string, unknown> {
  return Object.fromEntries(TIME_MULTIPLIER_CONFIG_KEYS.filter((key) => Object.hasOwn(ext, key)).map((key) => [key, ext[key]]));
}

function configuredClock(v: unknown): string | undefined {
  if (typeof v !== 'string') return undefined;
  const match = /^\s*([0-9]{1,2}):\s*([0-9]{1,2})$/.exec(v);
  if (!match || match[0] !== v || Number(match[1]) > 23 || Number(match[2]) > 59) return undefined;
  return `${match[1].padStart(2, '0')}:${match[2].padStart(2, '0')}`;
}

export function readTimeMultiplierSchedule(ext: Record<string, unknown> | null | undefined) {
  const advanced = ext?.time_multiplier_schema_version === TIME_MULTIPLIER_SCHEMA_VERSION;
  const input = ext?.time_multipliers;
  const disabled = { advanced, enabled: false, invert: false, remainder: undefined, items: [] as TimeMultiplierRule[] };
  if (ext?.enable_time_multipliers !== true || !Array.isArray(input)) return disabled;
  if (advanced && ((ext.invert_time_multipliers !== undefined && typeof ext.invert_time_multipliers !== 'boolean') ||
    (ext.invert_remainder_multiplier != null && !Number.isFinite(ext.invert_remainder_multiplier)))) return disabled;
  const items: TimeMultiplierRule[] = [];
  for (const value of input) {
    if (!value || typeof value !== 'object' || !Number.isFinite(value.multiplier)) return disabled;
    if (advanced) {
      if ((value.start !== undefined && typeof value.start !== 'string') ||
          (value.end !== undefined && typeof value.end !== 'string') ||
          (value.all_day !== undefined && typeof value.all_day !== 'boolean') ||
          (value.days != null && (!Array.isArray(value.days) ||
            value.days.some((day: unknown) => typeof day !== 'number' || !Number.isInteger(day) || day < 0 || day > 255)))) return disabled;
      if (value.all_day) {
        items.push({ multiplier: value.multiplier, days: value.days, all_day: true });
        continue;
      }
    } else if (typeof value.start !== 'string' || typeof value.end !== 'string') {
      // The old Rust Vec decoder rejected the whole array if one row lacked a typed field.
      return disabled;
    }
    const start = configuredClock(value.start);
    const end = configuredClock(value.end);
    if (start && end && start !== end) {
      // A legacy rule always applies every day; preserve the input order for overlaps.
      items.push({ start, end, multiplier: value.multiplier, days: advanced ? value.days : undefined });
    } else if (advanced) {
      // The advanced evaluator still considers nonmatching rows when resolving the remainder.
      items.push({ multiplier: value.multiplier, days: value.days });
    }
  }
  const remainder = ext.invert_remainder_multiplier;
  return {
    advanced,
    enabled: true,
    invert: advanced && ext.invert_time_multipliers === true,
    remainder: advanced && typeof remainder === 'number' && Number.isFinite(remainder) ? remainder : undefined,
    items,
  };
}

type DayMultiplierSegment = {
  startMin: number;
  endMin: number;
  rate: number;
};

function toClockMinutes(v: unknown): number | null {
  if (v == null || v === '') return null;
  if (typeof v === 'object' && typeof (v as { hour?: unknown }).hour === 'function') {
    const d = v as { hour: () => number; minute: () => number };
    return d.hour() * 60 + d.minute();
  }
  const m = /^(\d{1,2}):(\d{2})/.exec(String(v));
  if (!m) return null;
  return Number(m[1]) * 60 + Number(m[2]);
}

function weekdayApplies(days: number[] | undefined, weekday: number): boolean {
  return normalizeWeekdays(days).includes(weekday);
}

function prevWeekday(weekday: number): number {
  return weekday === 1 ? 7 : weekday - 1;
}

function intervalMatches(item: TimeMultiplierRule, minutes: number, weekday: number): boolean {
  if (isAllDayMultiplier(item)) return false;
  const start = toClockMinutes(item.start);
  const end = toClockMinutes(item.end);
  if (start == null || end == null || start === end) return false;
  if (start > end) {
    if (minutes >= start) return weekdayApplies(item.days, weekday);
    if (minutes < end) return weekdayApplies(item.days, prevWeekday(weekday));
    return false;
  }
  return minutes >= start && minutes < end && weekdayApplies(item.days, weekday);
}

function parseInvertRemainder(remainder?: number | null): number | undefined {
  if (remainder == null) return undefined;
  const n = Number(remainder);
  return Number.isFinite(n) && n >= 0 ? n : undefined;
}

export function resolveTimeMultiplierAt(
  items: TimeMultiplierRule[] | undefined,
  invert: boolean,
  weekday: number,
  minutes: number,
  remainder?: number | null,
): number {
  const list = items || [];
  if (list.length === 0) return 1;
  const rem = parseInvertRemainder(remainder);
  const matched = list.find((item) => intervalMatches(item, minutes, weekday));
  const hasAllDay = list.some((item) => isAllDayMultiplier(item) && weekdayApplies(item.days, weekday));
  if (matched) {
    if (invert && remainder == null && !hasAllDay) return 1;
    const n = Number(matched.multiplier);
    return Number.isFinite(n) ? n : 1;
  }
  const allDay = list.find((item) => isAllDayMultiplier(item) && weekdayApplies(item.days, weekday));
  if (allDay) {
    const n = Number(allDay.multiplier);
    return Number.isFinite(n) ? n : 1;
  }
  const first = list.find((item) => !isAllDayMultiplier(item) && weekdayApplies(item.days, weekday));
  if (!first) return 1;
  if (rem != null) return rem;
  if (invert) {
    const m = Number(first.multiplier);
    return Number.isFinite(m) && m > 0 ? 1 / m : 1;
  }
  return 1;
}

function collectBoundaries(items: TimeMultiplierRule[], weekday: number): number[] {
  const marks = new Set<number>([0, 1440]);
  const prev = prevWeekday(weekday);
  for (const item of items) {
    if (isAllDayMultiplier(item)) continue;
    const start = toClockMinutes(item.start);
    const end = toClockMinutes(item.end);
    if (start == null || end == null || start === end) continue;
    if (start > end) {
      if (weekdayApplies(item.days, weekday)) marks.add(start);
      if (weekdayApplies(item.days, prev)) marks.add(end);
    } else if (weekdayApplies(item.days, weekday)) {
      marks.add(start);
      marks.add(end);
    }
  }
  return [...marks].filter((n) => n >= 0 && n <= 1440).sort((a, b) => a - b);
}

export function buildDayMultiplierSegments(
  items: TimeMultiplierRule[] | undefined,
  invert: boolean,
  weekday: number,
  remainder?: number | null,
): DayMultiplierSegment[] {
  const list = items || [];
  const bounds = collectBoundaries(list, weekday);
  const segs: DayMultiplierSegment[] = [];
  for (let i = 0; i < bounds.length - 1; i++) {
    const startMin = bounds[i];
    const endMin = bounds[i + 1];
    if (endMin <= startMin) continue;
    const rate = resolveTimeMultiplierAt(list, invert, weekday, startMin, remainder);
    const last = segs[segs.length - 1];
    if (last && Math.abs(last.rate - rate) < 1e-9) {
      last.endMin = endMin;
    } else {
      segs.push({ startMin, endMin, rate });
    }
  }
  if (segs.length === 0) {
    return [{ startMin: 0, endMin: 1440, rate: 1 }];
  }
  return segs;
}

export function formatClockMinutes(min: number): string {
  if (min >= 1440) return '24:00';
  const h = Math.floor(min / 60);
  const m = min % 60;
  return `${String(h).padStart(2, '0')}:${String(m).padStart(2, '0')}`;
}
