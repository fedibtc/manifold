import type { ChipTone } from '@operator-ui/common-ui';
import type {
  GetFundsResponse,
  InventoryStatus,
  ReplenishmentStatus,
  Sats
} from '@operator-ui/types';

export interface SourceRow {
  key: string;
  source: string;
  available: Sats;
  status: InventoryStatus;
}

export interface BalanceRow {
  key: string;
  label: string;
  value: Sats;
  strong?: boolean;
}

export interface FundsBanner {
  variant: 'warn' | 'error';
  title: string;
  message: string;
}

const REPLENISHMENT_BANNERS: Record<Exclude<ReplenishmentStatus, 'ok'>, FundsBanner> = {
  warning: {
    variant: 'warn',
    title: 'Replenishment recommended',
    message: 'Available balance is below the warning threshold. Top up soon.'
  },
  critical: {
    variant: 'error',
    title: 'Critical balance',
    message:
      'Available balance is below the critical threshold — new requests may be rejected. Top up now.'
  }
};

const REPLENISHMENT_CHIPS: Record<ReplenishmentStatus, { label: string; tone: ChipTone }> = {
  ok: { label: 'Above thresholds', tone: 'ok' },
  warning: { label: 'Below warning threshold', tone: 'warn' },
  critical: { label: 'Critical', tone: 'bad' }
};

export const UNSPENDABLE_NOTE =
  "Some money in your gateway's wallet can't be spent yet. It can be a deposit that isn't confirmed, or what the gateway keeps back for its channels.";

const UNSPENDABLE_BANNER_MESSAGES: Record<Exclude<ReplenishmentStatus, 'ok'>, string> = {
  warning:
    "Available balance is low, and some money in your gateway's wallet can't be spent yet. If you topped up recently, wait for the deposit to confirm before you add more.",
  critical:
    "New requests may be rejected. Some money in your gateway's wallet can't be spent yet. If you topped up recently, wait for the deposit to confirm before you add more."
};

export interface FundsModel {
  availableBalance: Sats;
  banner: FundsBanner | null;
  note: string | null;
  balanceChip: { label: string; tone: ChipTone };
  balanceRows: BalanceRow[];
  sourceRows: SourceRow[];
}

// A top-up counts only once the gateway can spend it. Until then a low balance
// must not read as a request for a second one.
const bannerFor = (replenishment: ReplenishmentStatus, holdsUnspendable: boolean) => {
  if (replenishment === 'ok') return null;

  const banner = REPLENISHMENT_BANNERS[replenishment];
  return holdsUnspendable
    ? {
        ...banner,
        title: replenishment === 'critical' ? 'Critical balance' : 'Low balance',
        message: UNSPENDABLE_BANNER_MESSAGES[replenishment]
      }
    : banner;
};

export const deriveFunds = (data: GetFundsResponse): FundsModel => {
  const { balance, replenishment, gateway, stability_pool } = data;

  return {
    availableBalance: balance.available_balance,
    banner: bannerFor(replenishment, balance.holds_unspendable),
    note: balance.holds_unspendable ? UNSPENDABLE_NOTE : null,
    balanceChip: REPLENISHMENT_CHIPS[replenishment],
    balanceRows: [
      { key: 'spendable', label: 'Spendable', value: balance.spendable },
      { key: 'pending_incoming', label: 'Pending incoming', value: balance.pending_incoming },
      { key: 'pending_outgoing', label: 'Pending outgoing', value: balance.pending_outgoing },
      {
        key: 'in_flight_allocations',
        label: 'In-flight allocations',
        value: balance.in_flight_allocations
      },
      { key: 'fee_reserve', label: 'Fee reserve', value: balance.fee_reserve },
      {
        key: 'available_balance',
        label: 'Available',
        value: balance.available_balance,
        strong: true
      }
    ],
    sourceRows: [
      {
        key: 'gateway',
        source: gateway.gateway_name,
        available: gateway.available_amount,
        status: gateway.status
      },
      {
        key: 'stability_pool',
        source: 'Stability pool',
        available: stability_pool.available_amount,
        status: stability_pool.status
      }
    ]
  };
};
