import { type FormEvent, useState } from 'react';
import { useSetPayoutDestination } from '@/features/payouts/api/hooks/use-set-payout-destination/useSetPayoutDestination';
import {
  isPayoutDestinationFormat,
  normalizePayoutDestination
} from '@/features/payouts/utils/payoutDestination';
import { describeActionError } from '@/shared/utils/describeActionError';

const NOT_A_DESTINATION = 'Enter a Lightning address (name@example.com) or an LNURL (lnurl1…).';

export type PayoutAddressStep =
  | { kind: 'edit' }
  | { kind: 'confirm-change'; to: string }
  | { kind: 'confirm-remove' };

interface PayoutAddressFormOptions {
  /** The stored address, or null when none is saved. */
  destination: string | null;
  onClose: () => void;
  onDone: () => void;
}

/**
 * The payout address form: the typed value, its validation, the from → to
 * confirmation step, and the save. A first address saves at once; a change or
 * a removal is confirmed first.
 */
export const usePayoutAddressForm = ({
  destination,
  onClose,
  onDone
}: PayoutAddressFormOptions) => {
  const save = useSetPayoutDestination();
  const [value, setValue] = useState(destination ?? '');
  const [formatError, setFormatError] = useState<string | null>(null);
  const [step, setStep] = useState<PayoutAddressStep>({ kind: 'edit' });
  const normalized = normalizePayoutDestination(value);

  const store = (next: string | null) => {
    save.mutate(next, { onSuccess: onDone, onError: () => setStep({ kind: 'edit' }) });
  };

  const handleChange = (next: string) => {
    setValue(next);
    setFormatError(null);
  };

  const handleSave = () => {
    if (normalized === '') return;
    if (!isPayoutDestinationFormat(normalized)) {
      setFormatError(NOT_A_DESTINATION);
      return;
    }
    if (destination === null) {
      store(normalized);
    } else if (normalized === destination) {
      onClose();
    } else {
      setStep({ kind: 'confirm-change', to: normalized });
    }
  };

  const handleSubmit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    handleSave();
  };

  const handleBack = () => setStep({ kind: 'edit' });
  const handleAskRemove = () => setStep({ kind: 'confirm-remove' });
  const handleConfirmChange = () => {
    if (step.kind === 'confirm-change') store(step.to);
  };
  const handleConfirmRemove = () => store(null);

  return {
    step,
    value,
    canSave: normalized !== '',
    saving: save.isPending,
    error: formatError ?? (save.isError ? describeActionError(save.error) : null),
    handleChange,
    handleSave,
    handleSubmit,
    handleBack,
    handleAskRemove,
    handleConfirmChange,
    handleConfirmRemove
  };
};
