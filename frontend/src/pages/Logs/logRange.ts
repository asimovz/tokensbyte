import dayjs, { type Dayjs } from 'dayjs';
import utc from 'dayjs/plugin/utc.js';
import timezone from 'dayjs/plugin/timezone.js';

dayjs.extend(utc);
dayjs.extend(timezone);

// The picker edits wall-clock fields. A literal space avoids the application's
// display-only timezone interceptor converting those fields a second time.
export const LOG_MINUTE_FORMAT = 'YYYY-MM-DD[ ]HH:mm';
export type LogRange = [Dayjs | null, Dayjs | null] | null;

// Legacy profiles may contain "local" or an unsupported zone. Match the API fallback.
export function logDisplayZone(name: string): string {
  try {
    return new Intl.DateTimeFormat('en', { timeZone: name }).resolvedOptions().timeZone;
  } catch {
    return 'Asia/Shanghai';
  }
}

export function todayInZone(zone: string, now = dayjs()): [Dayjs, Dayjs] {
  const day = dayjs(now.tz(zone).format('YYYY-MM-DD'));
  return [day.startOf('day'), day.endOf('day')];
}

// One calendar month, not 30 days. The selected end minute is inclusive.
export function lastLogMinute(start: Dayjs): Dayjs {
  return start.startOf('minute').add(1, 'month').subtract(1, 'minute');
}

export function logRangeParams(range: LogRange, zone: string) {
  const start = range?.[0];
  const end = range?.[1];
  if (!start?.isValid() || !end?.isValid()) return null;
  const first = start.startOf('minute');
  const last = end.startOf('minute');
  if (last.isBefore(first) || last.isAfter(lastLogMinute(first))) return null;

  // Resolve offsets independently for intervals spanning daylight-saving changes.
  const from = first.format(LOG_MINUTE_FORMAT);
  const to = last.format(LOG_MINUTE_FORMAT);
  const a = dayjs.tz(from, zone);
  const b = dayjs.tz(to, zone);
  if (a.format(LOG_MINUTE_FORMAT) !== from || b.format(LOG_MINUTE_FORMAT) !== to || b.isBefore(a)) return null;
  return {
    start_date: a.toISOString(),
    // The server adds 1 ms to form its exclusive SQL upper bound.
    end_date: new Date(b.valueOf() + 59_999).toISOString(),
  };
}
