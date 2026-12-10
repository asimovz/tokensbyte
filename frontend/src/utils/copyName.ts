/**
 * 复制新增时的默认名称：剥掉旧的「副本」后缀重新追加，重名则递增序号。
 * 计费规则与转发规则的后端在创建时按名称唯一拦（api/billing_rules.rs:59、api/forward_rules.rs:101），
 * 所以副本名必须避开现有名称，否则管理员填完一整屏才发现保存不了。
 */
export function nextCopyName(base: string, taken: Array<string | null | undefined>): string {
  const used = new Set(taken.filter((n): n is string => !!n));
  const stem = (base || '').trim().replace(/\s*\((?:副本|copy)(?:\s*\d+)?\)$/i, '').replace(/\s*(?:副本|copy)(?:\s*\d+)?$/i, '').trim();
  let name = `${stem} 副本`;
  let n = 2;
  while (used.has(name)) {
    name = `${stem} 副本 ${n++}`;
  }
  return name;
}
