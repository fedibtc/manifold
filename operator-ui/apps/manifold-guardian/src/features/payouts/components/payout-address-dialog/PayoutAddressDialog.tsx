import { Button, TextInput } from '@operator-ui/common-ui';
import { DialogRows } from '@/features/payouts/components/dialog-rows/DialogRows';
import { usePayoutAddressForm } from '@/features/payouts/components/payout-address-dialog/usePayoutAddressForm';
import { PayoutDialog } from '@/features/payouts/components/payout-dialog/PayoutDialog';
import styles from './PayoutAddressDialog.module.css';

interface PayoutAddressDialogProps {
  /** The stored address, or null when none is saved. */
  destination: string | null;
  onClose: () => void;
  /** The address was saved or removed. */
  onDone: () => void;
}

/**
 * Adds, changes, or removes the Lightning payout address. A change and a
 * removal are confirmed from → to first: every later Lightning withdrawal goes
 * where this points.
 */
export const PayoutAddressDialog = ({ destination, onClose, onDone }: PayoutAddressDialogProps) => {
  const form = usePayoutAddressForm({ destination, onClose, onDone });
  const title = destination === null ? 'Add payout address' : 'Change payout address';

  if (form.step.kind === 'confirm-change' && destination !== null) {
    return (
      <PayoutDialog
        title="Change payout address?"
        onDismiss={form.handleBack}
        note="Every later Lightning withdrawal goes to the new address."
        footer={
          <>
            <Button variant="secondary" disabled={form.saving} onClick={form.handleBack}>
              Back
            </Button>

            <Button loading={form.saving} onClick={form.handleConfirmChange}>
              Change address
            </Button>
          </>
        }
      >
        <DialogRows
          rows={[
            { label: 'From', value: destination },
            { label: 'To', value: form.step.to }
          ]}
        />
      </PayoutDialog>
    );
  }

  if (form.step.kind === 'confirm-remove' && destination !== null) {
    return (
      <PayoutDialog
        title="Remove payout address?"
        onDismiss={form.handleBack}
        note="Withdrawals over Lightning stop until you add an address again. Ecash works without it."
        footer={
          <>
            <Button variant="secondary" disabled={form.saving} onClick={form.handleBack}>
              Back
            </Button>

            <Button variant="danger" loading={form.saving} onClick={form.handleConfirmRemove}>
              Remove address
            </Button>
          </>
        }
      >
        <DialogRows rows={[{ label: 'Address', value: destination }]} />
      </PayoutDialog>
    );
  }

  return (
    <PayoutDialog
      title={title}
      onDismiss={onClose}
      footerStart={
        destination !== null && (
          <button type="button" className={styles.dangerLink} onClick={form.handleAskRemove}>
            Remove address
          </button>
        )
      }
      footer={
        <>
          <Button variant="secondary" onClick={onClose}>
            Cancel
          </Button>

          <Button disabled={!form.canSave} loading={form.saving} onClick={form.handleSave}>
            Save address
          </Button>
        </>
      }
    >
      <form className={styles.form} onSubmit={form.handleSubmit}>
        <TextInput
          label="Lightning address or LNURL-pay"
          value={form.value}
          onChange={form.handleChange}
          disabled={form.saving}
          placeholder="operator@example.com"
          hint="A reusable Lightning address, like operator@example.com. One-time invoices won't work: every withdrawal uses this address."
          error={form.error ?? undefined}
        />
      </form>
    </PayoutDialog>
  );
};
