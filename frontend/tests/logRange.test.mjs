// Run with Node 24+: node --test tests/logRange.test.mjs
import assert from 'node:assert/strict';
import { test } from 'node:test';
import dayjs from 'dayjs';
import { logDisplayZone, logRangeParams, todayInZone } from '../src/pages/Logs/logRange.ts';

const zone = 'Asia/Shanghai';

test('invalid profile timezone cannot break the log page', () => {
  assert.equal(logDisplayZone('local'), zone);
  assert.equal(logDisplayZone('bad/zone'), zone);
  assert.equal(logDisplayZone('UTC'), 'UTC');
});

const params = (a, b, tz = zone) => logRangeParams([dayjs(a), dayjs(b)], tz);

test('both dates required, valid and ordered', () => {
  const now = dayjs();
  for (const v of [null, [null, now], [now, null], [dayjs('bad'), now], [now, dayjs('bad')]]) {
    assert.equal(logRangeParams(v, zone), null);
  }
  assert.equal(params('2026-10-02 13:01', '2026-10-02 13:00'), null);
  assert.equal(params('2026-10-01 00:00', '2026-12-31 00:00'), null);
});

test('default uses the display timezone even near UTC midnight', () => {
  const today = todayInZone(zone, dayjs('2026-09-30T16:01:00Z'));
  assert.deepEqual(logRangeParams(today, zone), {
    start_date: '2026-09-30T16:00:00.000Z', end_date: '2026-10-01T15:59:59.999Z',
  });
});

test('valid inclusive minute; no spill into next month', () => {
  assert.deepEqual(params('2026-10-01 00:00', '2026-10-31 23:59'), {
    start_date: '2026-09-30T16:00:00.000Z', end_date: '2026-10-31T15:59:59.999Z',
  });
  assert.deepEqual(params('2026-12-22 12:01:04', '2026-12-22 12:01:19'), {
    start_date: '2026-12-22T04:01:00.000Z', end_date: '2026-12-22T04:01:59.999Z',
  });
});

for (const [first, until] of [
  ['2026-10-01 00:00', '2026-11-01 00:00'],
  ['2026-12-15 17:42', '2027-01-15 17:42'],
  ['2026-01-31 00:00', '2026-02-28 00:00'],
  ['2024-01-31 00:00', '2024-02-29 00:00'],
  ['2024-02-01 00:00', '2024-03-01 00:00'],
  ['2026-03-15 10:15', '2026-04-15 10:15'],
]) {
  test('calendar month starting ' + first, () => {
    assert.ok(params(first, dayjs(until).subtract(1, 'minute')));
    assert.equal(params(first, until), null);
  });
}

test('use the timezone offset at each boundary, including DST', () => {
  assert.deepEqual(params('2026-03-01 00:00', '2026-03-31 23:59', 'America/New_York'), {
    start_date: '2026-03-01T05:00:00.000Z', end_date: '2026-04-01T03:59:59.999Z',
  });
});
