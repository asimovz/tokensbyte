/*
 * tokensbyte opensource
 * (c) 2026 tokensbyte.ai
 * @copyright      Copyright netbcloud/wstianxia 
 * @license        MIT (https://www.tokensbyte.ai/)
 */

import React, { useState } from 'react';
import { Card, Table, Tag, Row, Col, Statistic, DatePicker, Tabs, Spin, Typography, Radio, Button } from 'antd';
import { useTranslation } from 'react-i18next';
import { useThemeStore } from '../store/theme';
import useSettingsStore from '../store/settings';
import request from '../utils/request';
import dayjs from 'dayjs';
import { formatApiDateTime, parseApiTimeAsUtc } from '../utils/timedisplay';
import { toDateRangeParams } from '../utils/dateRangeParams';
import { rechargeTypeLabel } from '../utils/rechargeType';

const { Text } = Typography;

interface WalletDetailsViewProps {
  user: {
    id?: string | number;
    user_id?: string | number;
    username?: string;
    used_quota?: number;
    gift_used_quota?: number;
    credit_limit?: number;
    balance?: number;
    gift_balance?: number;
  };
  recharges: any[];
  loading?: boolean;
  isLight?: boolean;
  currencySymbol?: string;
  /** 使用 team-marketing 专用 API 获取消费统计（用于推荐人查看推荐用户的消费数据） */
  useReferralApi?: boolean;
}

const WalletDetailsView: React.FC<WalletDetailsViewProps> = ({
  user,
  recharges = [],
  loading = false,
  isLight: customIsLight,
  currencySymbol: customCurrencySymbol,
  useReferralApi = false,
}) => {
  const { t } = useTranslation('team_marketing');
  
  // 动态读取主题
  const { themeMode } = useThemeStore();
  const isLight = customIsLight !== undefined ? customIsLight : themeMode === 'light';

  // 动态读取币种符号
  const { settings } = useSettingsStore();
  const currencySymbol = customCurrencySymbol !== undefined ? customCurrencySymbol : (settings?.currency?.currency_symbol || '$');

  // 组件局部状态控制日期过滤，使外部完全解耦
  const [activePreset, setActivePreset] = useState<string | null>('thisMonth');
  const [filterRange, setFilterRange] = useState<any>(() => {
    const now = dayjs();
    return [now.startOf('month'), now.endOf('month')];
  });

  const [consumed, setConsumed] = useState<{ system: number; gift: number; asOf?: string; cached: boolean } | null>(null);
  const [consumedLoading, setConsumedLoading] = useState<boolean>(true);

  React.useEffect(() => {
    setConsumed(null);
    if (!user?.id) {
      setConsumedLoading(false);
      return;
    }
    const controller = new AbortController();
    const { signal } = controller;
    const { start_date, end_date } = toDateRangeParams(filterRange);

    setConsumedLoading(true);

    // 推荐人查看推荐用户时，使用 team-marketing 专用 API
    const query = useReferralApi
      ? request.get(`/team-marketing/referral/${user.id}/consumption-stats`, { signal, params: { start_date, end_date } })
      : request.get('/logs', {
          signal, headers: { 'X-Stats-Meta': '1' },
          params: { user_id: user.id, start_date, end_date, per_page: 1, wallet_summary: 1 },
        });
    query.then((res: any) => {
      if (signal.aborted || res?._stats_meta?.state === 'unavailable') return;
      if (!Number.isFinite(res?.total_system_cost) || !Number.isFinite(res?.total_gift_cost)) return;
      setConsumed({
        system: res.total_system_cost, gift: res.total_gift_cost,
        asOf: res._stats_meta?.as_of, cached: res._stats_meta?.state === 'cached',
      });
    }).catch(() => {
      if (!signal.aborted) setConsumed(null);
    }).finally(() => {
      if (!signal.aborted) setConsumedLoading(false);
    });
    return () => controller.abort();
  }, [filterRange, user.id, useReferralApi]);

  const handlePresetChange = (preset: string) => {
    setActivePreset(preset);
    const now = dayjs();
    let range: [dayjs.Dayjs, dayjs.Dayjs] | null = null;
    switch (preset) {
      case 'today':
        range = [now.startOf('day'), now.endOf('day')];
        break;
      case 'yesterday':
        const yesterday = now.subtract(1, 'day');
        range = [yesterday.startOf('day'), yesterday.endOf('day')];
        break;
      case 'thisMonth':
        range = [now.startOf('month'), now.endOf('month')];
        break;
      case 'lastMonth':
        const lastMonth = now.subtract(1, 'month');
        range = [lastMonth.startOf('month'), lastMonth.endOf('month')];
        break;
      case 'thisYear':
        range = [now.startOf('year'), now.endOf('year')];
        break;
      case 'lastHalfYear':
        range = [now.subtract(6, 'month').startOf('day'), now.endOf('day')];
        break;
      case 'lastYear':
        range = [now.subtract(1, 'year').startOf('day'), now.endOf('day')];
        break;
      case 'all':
        range = null;
        break;
      default:
        range = null;
    }
    setFilterRange(range);
  };

  const handleRangeChange = (dates: any) => {
    setFilterRange(dates);
    setActivePreset(null); // 手动调节日期时清除快捷键高亮
  };

  const filteredRecharges = recharges.filter((r: any) => {
    if (!filterRange || !filterRange[0] || !filterRange[1]) return true;
    const rMs = parseApiTimeAsUtc(r.created_at)?.getTime();
    if (rMs == null) return false;
    return rMs >= filterRange[0].startOf('day').valueOf() && rMs <= filterRange[1].endOf('day').valueOf();
  });

  const systemRecharges = filteredRecharges.filter((r: any) => (r.wallet_type || 'system') === 'system');
  const giftRecharges = filteredRecharges.filter((r: any) => (r.wallet_type || 'system') === 'gift');
  const creditRecharges = filteredRecharges.filter((r: any) => (r.wallet_type || 'system') === 'credit');

  const isArkLedger = (type: string) => type === 'ark_video_consume' || type === 'ark_video_refund';
  // 充值合计只统计真实入金，排除方舟监控扣费/退款（退款为正会污染「充值」）
  const totalSystemRecharge = systemRecharges
    .filter((r: any) => !isArkLedger(r.recharge_type || ''))
    .reduce((sum, r) => sum + (Number(r.amount) || 0), 0);
  const totalGiftRecharge = giftRecharges
    .filter((r: any) => !isArkLedger(r.recharge_type || ''))
    .reduce((sum, r) => sum + (Number(r.amount) || 0), 0);
  const totalCreditRecharge = creditRecharges.reduce((sum, r) => sum + (Number(r.amount) || 0), 0);
  // 方舟流水：consume 为负、refund 为正 → 净消费 = -SUM(amount)；叠加到 /logs 消费合计
  const arkNetConsume = (rows: any[]) =>
    rows
      .filter((r: any) => isArkLedger(r.recharge_type || ''))
      .reduce((sum, r) => sum - (Number(r.amount) || 0), 0);
  const periodConsumedSystem = consumed ? consumed.system + arkNetConsume(systemRecharges) : '—';
  const periodConsumedGift = consumed ? consumed.gift + arkNetConsume(giftRecharges) : '—';
  
  const systemUsed = user.used_quota || 0;
  const giftUsed = user.gift_used_quota || 0;
  const creditLimit = user.credit_limit || 0;

  const getFilterTextPrefix = () => {
    if (activePreset === 'today') return '当日';
    if (activePreset === 'yesterday') return '前一日';
    if (activePreset === 'thisMonth') return '当月';
    if (activePreset === 'lastMonth') return '上月';
    if (activePreset === 'thisYear') return '当年';
    if (activePreset === 'lastHalfYear') return '近半年';
    if (activePreset === 'lastYear') return '近一年';
    if (activePreset === 'all') return '全部';
    if (filterRange && filterRange[0] && filterRange[1]) return '筛选期内';
    return '累计';
  };
  const timePrefix = getFilterTextPrefix();

  const statisticValueStyle = {
    color: isLight ? '#1f2937' : '#fff',
    fontSize: '18px',
    whiteSpace: 'nowrap',
    fontWeight: 500,
  };

  const getCreditValueStyle = () => ({
    color: isLight ? '#1890ff' : '#69b1ff',
    fontSize: '18px',
    whiteSpace: 'nowrap',
    fontWeight: 500,
  });

  const rechargeColumns = [
    { title: t('recharge_id', 'ID'), dataIndex: 'id', key: 'id', width: 60 },
    {
      title: t('amount', '金额'),
      dataIndex: 'amount',
      key: 'amount',
      width: 140,
      render: (amount: number) => (
        <Text style={{ color: amount > 0 ? '#52c41a' : amount < 0 ? '#ff4d4f' : undefined, fontWeight: 500, whiteSpace: 'nowrap' }}>
          {amount > 0 ? '+' : (amount < 0 ? '-' : '')}{Math.abs(amount).toFixed(6)}
        </Text>
      ),
    },
    {
      title: t('recharge_type', '类型'),
      dataIndex: 'recharge_type',
      key: 'recharge_type',
      width: 120,
      render: (type: string, record: any) => (
        <Tag style={{ whiteSpace: 'nowrap' }}>
          {rechargeTypeLabel(type, record.wallet_type)}
        </Tag>
      ),
    },
    {
      title: t('remark', '备注'),
      dataIndex: 'remark',
      key: 'remark',
      width: 200,
      ellipsis: true,
      render: (text: string) => <span title={text}>{text || '-'}</span>,
    },
    {
      title: t('operator', '操作人'),
      dataIndex: 'operator',
      key: 'operator',
      width: 100,
      render: (text: string) => <Text style={{ whiteSpace: 'nowrap' }}>{text || '-'}</Text>,
    },
    {
      title: t('time', '时间'),
      dataIndex: 'created_at',
      key: 'created_at',
      width: 160,
      render: (tVal: string) => <Text style={{ fontSize: 12, whiteSpace: 'nowrap' }}>{formatApiDateTime(tVal, 'YYYY/MM/DD HH:mm:ss')}</Text>,
    },
  ];

  if (loading) {
    return <div style={{ padding: 40, textAlign: 'center' }}><Spin /></div>;
  }

  // 构建 Tab 列表，信控额度 Tab 仅在有信控记录或额度 > 0 时显示
  const showCreditTab = creditRecharges.length > 0 || creditLimit > 0;

  return (
    <div>
      <div style={{ display: 'flex', flexDirection: 'column', gap: 8, marginBottom: 16 }}>
        <div style={{ display: 'flex', flexWrap: 'wrap', gap: 8, alignItems: 'center' }}>
          <Radio.Group 
            value={activePreset} 
            onChange={(e) => handlePresetChange(e.target.value)} 
            size="small"
            buttonStyle="outline"
          >
            <Radio.Button value="today">{t('today', '当日')}</Radio.Button>
            <Radio.Button value="yesterday">{t('yesterday', '前一日')}</Radio.Button>
            <Radio.Button value="thisMonth">{t('this_month', '当月')}</Radio.Button>
            <Radio.Button value="lastMonth">{t('last_month', '上月')}</Radio.Button>
            <Radio.Button value="thisYear">{t('this_year', '当年')}</Radio.Button>
            <Radio.Button value="lastHalfYear">{t('last_half_year', '最近半年')}</Radio.Button>
            <Radio.Button value="lastYear">{t('last_year', '最近一年')}</Radio.Button>
            <Radio.Button value="all">{t('all_time', '全部')}</Radio.Button>
          </Radio.Group>
          {filterRange && (
            <Button size="small" type="link" onClick={() => { setFilterRange(null); setActivePreset(null); }} style={{ padding: 0, fontSize: 12 }}>
              {t('reset', '重置')}
            </Button>
          )}
        </div>
        <DatePicker.RangePicker 
          value={filterRange} 
          onChange={handleRangeChange} 
          style={{ width: '100%' }} 
        />
        {!consumedLoading && (!consumed || consumed.asOf) && (
          <Text type="secondary" role="status">
            {!consumed ? '所选期间消费统计暂不可用，请稍后再查。'
              : (consumed.cached ? '消费缓存截至 ' : '消费统计截至 ') + formatApiDateTime(consumed.asOf)}
          </Text>
        )}
      </div>

      <Tabs defaultActiveKey="system" items={[
        {
          key: 'system',
          label: t('system_wallet_details', '系统钱包明细'),
          children: (
            <div>
              <Row gutter={16} style={{ marginBottom: 16 }}>
                <Col span={6}>
                  <Card size="small" style={{ background: isLight ? 'rgba(0,0,0,0.02)' : 'rgba(255,255,255,0.02)', border: 'none' }}>
                    <Statistic title={<span style={{ color: isLight ? 'rgba(0,0,0,0.45)' : 'rgba(255,255,255,0.45)' }}>当前系统账户余额</span>} value={user.balance || 0} precision={6} prefix={currencySymbol} valueStyle={statisticValueStyle} />
                  </Card>
                </Col>
                <Col span={6}>
                  <Card size="small" style={{ background: isLight ? 'rgba(0,0,0,0.02)' : 'rgba(255,255,255,0.02)', border: 'none' }}>
                    <Statistic title={<span style={{ color: isLight ? 'rgba(0,0,0,0.45)' : 'rgba(255,255,255,0.45)' }}>{`${timePrefix}充值记录`}</span>} value={totalSystemRecharge} precision={6} prefix={currencySymbol} valueStyle={statisticValueStyle} />
                  </Card>
                </Col>
                <Col span={6}>
                  <Card size="small" style={{ background: isLight ? 'rgba(0,0,0,0.02)' : 'rgba(255,255,255,0.02)', border: 'none' }}>
                    <Statistic title={<span style={{ color: isLight ? 'rgba(0,0,0,0.45)' : 'rgba(255,255,255,0.45)' }}>{`${timePrefix}消费合计`}</span>} value={periodConsumedSystem} precision={6} prefix={consumed ? currencySymbol : null} valueStyle={statisticValueStyle} loading={consumedLoading} />
                  </Card>
                </Col>
                <Col span={6}>
                  <Card size="small" style={{ background: isLight ? 'rgba(0,0,0,0.02)' : 'rgba(255,255,255,0.02)', border: 'none' }}>
                    <Statistic title={<span style={{ color: isLight ? 'rgba(0,0,0,0.45)' : 'rgba(255,255,255,0.45)' }}>历史全部消费合计</span>} value={systemUsed} precision={6} prefix={currencySymbol} valueStyle={statisticValueStyle} />
                  </Card>
                </Col>
              </Row>
              <Table
                dataSource={systemRecharges}
                columns={rechargeColumns}
                rowKey="id"
                pagination={{ pageSize: 20 }}
                scroll={{ x: 'max-content' }}
                size="small"
                locale={{ emptyText: t('no_system_recharges', '该期间暂无系统钱包明细') }}
              />
            </div>
          )
        },
        {
          key: 'gift',
          label: t('gift_wallet_details', '赠送钱包明细'),
          children: (
            <div>
              <Row gutter={16} style={{ marginBottom: 16 }}>
                <Col span={6}>
                  <Card size="small" style={{ background: isLight ? 'rgba(0,0,0,0.02)' : 'rgba(255,255,255,0.02)', border: 'none' }}>
                    <Statistic title={<span style={{ color: isLight ? 'rgba(0,0,0,0.45)' : 'rgba(255,255,255,0.45)' }}>当前赠送账户余额</span>} value={user.gift_balance || 0} precision={6} prefix={currencySymbol} valueStyle={statisticValueStyle} />
                  </Card>
                </Col>
                <Col span={6}>
                  <Card size="small" style={{ background: isLight ? 'rgba(0,0,0,0.02)' : 'rgba(255,255,255,0.02)', border: 'none' }}>
                    <Statistic title={<span style={{ color: isLight ? 'rgba(0,0,0,0.45)' : 'rgba(255,255,255,0.45)' }}>{`${timePrefix}获得赠送`}</span>} value={totalGiftRecharge} precision={6} prefix={currencySymbol} valueStyle={statisticValueStyle} />
                  </Card>
                </Col>
                <Col span={6}>
                  <Card size="small" style={{ background: isLight ? 'rgba(0,0,0,0.02)' : 'rgba(255,255,255,0.02)', border: 'none' }}>
                    <Statistic title={<span style={{ color: isLight ? 'rgba(0,0,0,0.45)' : 'rgba(255,255,255,0.45)' }}>{`${timePrefix}使用赠送`}</span>} value={periodConsumedGift} precision={6} prefix={consumed ? currencySymbol : null} valueStyle={statisticValueStyle} loading={consumedLoading} />
                  </Card>
                </Col>
                <Col span={6}>
                  <Card size="small" style={{ background: isLight ? 'rgba(0,0,0,0.02)' : 'rgba(255,255,255,0.02)', border: 'none' }}>
                    <Statistic title={<span style={{ color: isLight ? 'rgba(0,0,0,0.45)' : 'rgba(255,255,255,0.45)' }}>历史全部赠送使用</span>} value={giftUsed} precision={6} prefix={currencySymbol} valueStyle={statisticValueStyle} />
                  </Card>
                </Col>
              </Row>
              <Table
                dataSource={giftRecharges}
                columns={rechargeColumns}
                rowKey="id"
                pagination={{ pageSize: 20 }}
                scroll={{ x: 'max-content' }}
                size="small"
                locale={{ emptyText: t('no_gift_recharges', '该期间暂无赠送钱包明细') }}
              />
            </div>
          )
        },
        ...(showCreditTab ? [{
          key: 'credit',
          label: '💳 信控额度明细',
          children: (
            <div>
              <Row gutter={16} style={{ marginBottom: 16 }}>
                <Col span={12}>
                  <Card size="small" style={{ background: isLight ? 'rgba(0,0,0,0.02)' : 'rgba(255,255,255,0.02)', border: 'none' }}>
                    <Statistic title={<span style={{ color: isLight ? 'rgba(0,0,0,0.45)' : 'rgba(255,255,255,0.45)' }}>当前信控额度</span>} value={creditLimit} precision={6} prefix={currencySymbol} valueStyle={getCreditValueStyle()} />
                  </Card>
                </Col>
                <Col span={12}>
                  <Card size="small" style={{ background: isLight ? 'rgba(0,0,0,0.02)' : 'rgba(255,255,255,0.02)', border: 'none' }}>
                    <Statistic title={<span style={{ color: isLight ? 'rgba(0,0,0,0.45)' : 'rgba(255,255,255,0.45)' }}>{(filterRange && filterRange[0] && filterRange[1]) ? '筛选期内信控调整' : '累计信控调整'}</span>} value={totalCreditRecharge} precision={6} prefix={currencySymbol} valueStyle={statisticValueStyle} />
                  </Card>
                </Col>
              </Row>
              <Table
                dataSource={creditRecharges}
                columns={rechargeColumns}
                rowKey="id"
                pagination={{ pageSize: 20 }}
                scroll={{ x: 'max-content' }}
                size="small"
                locale={{ emptyText: '该期间暂无信控额度变更记录' }}
              />
            </div>
          )
        }] : [])
      ]} />
    </div>
  );
};

export default WalletDetailsView;
