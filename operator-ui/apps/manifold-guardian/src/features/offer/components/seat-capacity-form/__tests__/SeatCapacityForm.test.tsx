import type { AdminRequest } from '@operator-ui/types';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import * as adminCallModule from '@/shared/api/adminCall';
import { CAPACITY_KEY } from '@/shared/api/hooks/use-capacity/useCapacity';
import {
  describeAutomaticLimit,
  describeDataLimit,
  parseSeatCapacity,
  SeatCapacityForm
} from '../SeatCapacityForm';

let storedMaxSeats: number | null = 4;
let dataMaxSeats: number | null = null;
let writeError: Error | null = null;
/** Seats the daemon reports. The floor counts the ones not decommissioned, the
 *  same way `Db::set_max_seats` does. Empty by default so a test opts in to the
 *  floor rather than inheriting it. */
let storedSeats: { decommissioned: boolean }[] = [];
/** A seat list that never answers, to prove the field still works without it. */
let seatsUnavailable = false;

const mockDaemon = () =>
  vi.spyOn(adminCallModule, 'adminCall').mockImplementation(async (request: AdminRequest) => {
    if (request === 'ShowCapacity') {
      return {
        max_seats: storedMaxSeats,
        memory_max_seats: 9,
        policy_max_seats: 12,
        cpu_max_seats: null,
        cpu_benchmark: {
          cpu_count: 16,
          iterations_per_sec: 12_600,
          single_core_iterations_per_sec: 810
        },
        disk_max_seats: null,
        unlock_max_seats: 12,
        monthly_data_budget: dataMaxSeats === null ? 'unlimited' : String(dataMaxSeats * 65),
        seat_monthly_data_gb: 65,
        data_max_seats: dataMaxSeats,
        available_slots: storedMaxSeats ?? 9
      } as never;
    }
    if (request === 'ListSeats') {
      if (seatsUnavailable) throw new Error('seat list unavailable');
      return { seats: storedSeats, backup_scan: null } as never;
    }
    if (typeof request !== 'string' && 'SetCapacity' in request) {
      if (writeError) throw writeError;
      storedMaxSeats = request.SetCapacity.max_seats;
      return {} as never;
    }
    throw new Error('unexpected admin request');
  });

const activeSeats = (count: number) =>
  Array.from({ length: count }, () => ({ decommissioned: false }));

const renderForm = () => {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(
    <QueryClientProvider client={client}>
      <SeatCapacityForm />
    </QueryClientProvider>
  );
  return client;
};

afterEach(() => {
  vi.restoreAllMocks();
  storedMaxSeats = 4;
  dataMaxSeats = null;
  writeError = null;
  storedSeats = [];
  seatsUnavailable = false;
});

const limits = {
  max_seats: null,
  available_slots: 0,
  cpu_benchmark: { cpu_count: 16, iterations_per_sec: 12_600, single_core_iterations_per_sec: 810 },
  disk_max_seats: null,
  unlock_max_seats: 12,
  monthly_data_budget: 'unlimited' as const,
  seat_monthly_data_gb: 65,
  data_max_seats: null
};

it('should name the CPU limit beside memory only while a CPU limit applies', () => {
  expect(
    describeAutomaticLimit({
      ...limits,
      memory_max_seats: 9,
      policy_max_seats: 12,
      cpu_max_seats: 2
    })
  ).toBe('Up to 2 seats for this host now. Memory allows 9 seats, CPU 2 seats.');
  // Memory binds below CPU; a CPU limit of 1 reads in the singular.
  expect(
    describeAutomaticLimit({
      ...limits,
      memory_max_seats: 0,
      policy_max_seats: 12,
      cpu_max_seats: 1
    })
  ).toBe('Up to 0 seats for this host now. Memory allows 0 seats, CPU 1 seat.');
  // The policy limit binds below both.
  expect(
    describeAutomaticLimit({
      ...limits,
      memory_max_seats: 9,
      policy_max_seats: 3,
      cpu_max_seats: 5
    })
  ).toBe('Up to 3 seats for this host now. Memory allows 9 seats, CPU 5 seats.');
  // A CPU limit of zero stops sales; it is not an absent limit.
  expect(
    describeAutomaticLimit({
      ...limits,
      memory_max_seats: 9,
      policy_max_seats: 12,
      cpu_max_seats: 0
    })
  ).toBe('Up to 0 seats for this host now. Memory allows 9 seats, CPU 0 seats.');
  // Without a CPU limit the line names no limit, as before CPU limits.
  expect(
    describeAutomaticLimit({
      ...limits,
      memory_max_seats: 9,
      policy_max_seats: 12,
      cpu_max_seats: null
    })
  ).toBe('Up to 9 seats for this host now.');
  expect(
    describeAutomaticLimit({
      ...limits,
      memory_max_seats: 9,
      policy_max_seats: 1,
      cpu_max_seats: null
    })
  ).toBe('Up to 1 seat for this host now.');
});

it('should name the disk limit beside memory and CPU only while a disk limit applies', () => {
  // A 512 GB drive's 6 seats bind below memory's 9 and CPU's 8.
  expect(
    describeAutomaticLimit({
      ...limits,
      memory_max_seats: 9,
      policy_max_seats: 12,
      cpu_max_seats: 8,
      disk_max_seats: 6
    })
  ).toBe('Up to 6 seats for this host now. Memory allows 9 seats, CPU 8 seats, disk 6 seats.');
  // Without a CPU limit the disk limit alone joins memory, and is named even
  // where memory binds below it.
  expect(
    describeAutomaticLimit({
      ...limits,
      memory_max_seats: 4,
      policy_max_seats: 12,
      cpu_max_seats: null,
      disk_max_seats: 12
    })
  ).toBe('Up to 4 seats for this host now. Memory allows 4 seats, disk 12 seats.');
  // A disk limit of zero stops sales; it is not an absent limit.
  expect(
    describeAutomaticLimit({
      ...limits,
      memory_max_seats: 9,
      policy_max_seats: 12,
      cpu_max_seats: null,
      disk_max_seats: 0
    })
  ).toBe('Up to 0 seats for this host now. Memory allows 9 seats, disk 0 seats.');
});

it('should say seats unlock week by week only while fewer are unlocked than the host allows', () => {
  // A new host: 3 unlocked, below memory's 9.
  expect(
    describeAutomaticLimit({
      ...limits,
      memory_max_seats: 9,
      policy_max_seats: 12,
      cpu_max_seats: null,
      unlock_max_seats: 3
    })
  ).toBe('Up to 3 seats for this host now. Seats unlock week by week: 3 so far.');
  // Beside an applying limit, after its share.
  expect(
    describeAutomaticLimit({
      ...limits,
      memory_max_seats: 9,
      policy_max_seats: 12,
      cpu_max_seats: 5,
      unlock_max_seats: 4
    })
  ).toBe(
    'Up to 4 seats for this host now. Memory allows 9 seats, CPU 5 seats. Seats unlock week by week: 4 so far.'
  );
  // Unlocked as many as the host allows: the host's limits are the reason.
  expect(
    describeAutomaticLimit({
      ...limits,
      memory_max_seats: 9,
      policy_max_seats: 12,
      cpu_max_seats: null,
      unlock_max_seats: 9
    })
  ).toBe('Up to 9 seats for this host now.');
  // The policy limit below the unlocked seats binds, not the unlock.
  expect(
    describeAutomaticLimit({
      ...limits,
      memory_max_seats: 9,
      policy_max_seats: 2,
      cpu_max_seats: null,
      unlock_max_seats: 3
    })
  ).toBe('Up to 2 seats for this host now.');
});

it('should name monthly data beside memory and CPU while a data limit applies', () => {
  expect(
    describeAutomaticLimit({
      ...limits,
      memory_max_seats: 9,
      policy_max_seats: 12,
      cpu_max_seats: 4,
      data_max_seats: 2
    })
  ).toBe(
    'Up to 2 seats for this host now. Memory allows 9 seats, CPU 4 seats, monthly data 2 seats.'
  );
  // Without a CPU limit only the data limit joins memory.
  expect(
    describeAutomaticLimit({
      ...limits,
      memory_max_seats: 9,
      policy_max_seats: 12,
      cpu_max_seats: null,
      data_max_seats: 2
    })
  ).toBe('Up to 2 seats for this host now. Memory allows 9 seats, monthly data 2 seats.');
  // A data limit above memory still applies, so it is named; memory binds.
  expect(
    describeAutomaticLimit({
      ...limits,
      memory_max_seats: 3,
      policy_max_seats: 12,
      cpu_max_seats: null,
      data_max_seats: 7
    })
  ).toBe('Up to 3 seats for this host now. Memory allows 3 seats, monthly data 7 seats.');
});

// `1e3` is a valid float, which `Number()` would read as 1000.
it.each(['', '-1', '2.5', '4294967296', '1e3'])('should reject invalid capacity %j', (value) => {
  expect(parseSeatCapacity(value)).toEqual({
    ok: false,
    error: 'Enter a whole number from 0 to 4294967295.'
  });
});

it('should preserve an edited limit through refresh and save it', async () => {
  const adminCall = mockDaemon();
  const client = renderForm();
  const input = await screen.findByLabelText('Maximum active seats');

  expect(input).toHaveValue('4');
  fireEvent.change(input, { target: { value: '6' } });

  storedMaxSeats = 8;
  await act(() => client.invalidateQueries({ queryKey: CAPACITY_KEY }));
  expect(input).toHaveValue('6');

  fireEvent.click(screen.getByRole('button', { name: 'Save seat limit' }));
  await waitFor(() => expect(adminCall).toHaveBeenCalledWith({ SetCapacity: { max_seats: 6 } }));
  expect(screen.getByRole('button', { name: 'Save seat limit' })).toBeDisabled();
});

// maan2003 on PR #39: the operator should meet the floor in the form, not as a
// daemon error after pressing Save.
it('should accept a limit at the active seat count', () => {
  expect(parseSeatCapacity('3', 3)).toEqual({ ok: true, maxSeats: 3 });
});

it('should reject a limit below the active seat count', () => {
  expect(parseSeatCapacity('2', 3)).toEqual({
    ok: false,
    error: 'You have 3 active seats. Decommission a seat before lowering the limit below that.'
  });
});

it('should say seat in the singular for a single active seat', () => {
  expect(parseSeatCapacity('0', 1)).toEqual({
    ok: false,
    error: 'You have 1 active seat. Decommission a seat before lowering the limit below that.'
  });
});

// Without the seat list there is no floor to check, and the daemon still holds it.
it('should skip the floor when the active seat count is unknown', () => {
  expect(parseSeatCapacity('0', null)).toEqual({ ok: true, maxSeats: 0 });
});

it('should tell the operator the floor before they hit it', async () => {
  storedSeats = activeSeats(3);
  mockDaemon();
  renderForm();

  await screen.findByText('3 seats are active. The limit cannot go below that.');
});

// The operator gets the floor from the hint and an inline message rather than
// from a round trip to the daemon.
it('should refuse a below-floor limit without calling the daemon', async () => {
  storedSeats = activeSeats(3);
  const adminCall = mockDaemon();
  renderForm();
  const input = await screen.findByLabelText('Maximum active seats');
  await screen.findByText('3 seats are active. The limit cannot go below that.');

  fireEvent.change(input, { target: { value: '2' } });
  fireEvent.click(screen.getByRole('button', { name: 'Save seat limit' }));

  await screen.findByText(
    'You have 3 active seats. Decommission a seat before lowering the limit below that.'
  );
  expect(adminCall).not.toHaveBeenCalledWith({ SetCapacity: { max_seats: 2 } });
});

// A number field empties "2,587" in Firefox and Safari (HTML value sanitization),
// and jsdom follows the spec, so this fails on a number field.
it('should save a grouped limit as the number it shows', async () => {
  const adminCall = mockDaemon();
  renderForm();
  const input = await screen.findByLabelText('Maximum active seats');

  fireEvent.change(input, { target: { value: '2,587' } });
  fireEvent.click(screen.getByRole('button', { name: 'Save seat limit' }));

  await waitFor(() => expect(adminCall).toHaveBeenCalledWith({ SetCapacity: { max_seats: 2587 } }));
});

// The floor lives in the validator, and the count can move under a form the
// operator left open.
it('should keep the floor in the validator for values the field lets through', () => {
  expect(parseSeatCapacity('2', 3).ok).toBe(false);
});

it('should count only seats that are not decommissioned', async () => {
  storedSeats = [...activeSeats(2), { decommissioned: true }];
  mockDaemon();
  renderForm();

  await screen.findByText('2 seats are active. The limit cannot go below that.');
});

// The seat list only sharpens the error, so losing it must not cost the
// operator the field.
it('should still allow a save when the seat list cannot be read', async () => {
  seatsUnavailable = true;
  const adminCall = mockDaemon();
  renderForm();
  const input = await screen.findByLabelText('Maximum active seats');

  fireEvent.change(input, { target: { value: '6' } });
  fireEvent.click(screen.getByRole('button', { name: 'Save seat limit' }));

  await waitFor(() => expect(adminCall).toHaveBeenCalledWith({ SetCapacity: { max_seats: 6 } }));
});

it('should show the daemon refusal', async () => {
  writeError = new Error('cannot set max seats to 2; 4 seats are active');
  mockDaemon();
  renderForm();
  const input = await screen.findByLabelText('Maximum active seats');

  fireEvent.change(input, { target: { value: '2' } });
  fireEvent.click(screen.getByRole('button', { name: 'Save seat limit' }));

  await screen.findByText('cannot set max seats to 2; 4 seats are active');
});

it('should show an automatic limit without a number and keep it on save', async () => {
  storedMaxSeats = null;
  const adminCall = mockDaemon();
  renderForm();
  const automatic = await screen.findByLabelText('Automatic');

  expect(automatic).toBeChecked();
  expect(screen.queryByLabelText('Maximum active seats')).toBeNull();
  // The lower of the policy (12) and memory (9) limits.
  expect(screen.getByText('Up to 9 seats for this host now.')).toBeInTheDocument();

  fireEvent.click(automatic);
  fireEvent.change(screen.getByLabelText('Maximum active seats'), { target: { value: '5' } });
  fireEvent.click(screen.getByRole('button', { name: 'Save seat limit' }));
  await waitFor(() => expect(adminCall).toHaveBeenCalledWith({ SetCapacity: { max_seats: 5 } }));
});

it('should count the monthly data limit in the automatic figure', async () => {
  storedMaxSeats = null;
  dataMaxSeats = 3;
  mockDaemon();
  renderForm();

  await screen.findByText(
    'Up to 3 seats for this host now. Memory allows 9 seats, monthly data 3 seats.'
  );
});

it('should say why a manual limit sells only what monthly data allows', async () => {
  storedMaxSeats = 10;
  dataMaxSeats = 2;
  mockDaemon();
  renderForm();

  await screen.findByText('Your limit is 10 seats. Monthly data allows 2 seats.');
});

const withData = (max: number | null, memory: number, policy: number, data: number | null) => ({
  ...limits,
  max_seats: max,
  memory_max_seats: memory,
  policy_max_seats: policy,
  cpu_max_seats: null,
  seat_monthly_data_gb: 65,
  data_max_seats: data,
  available_slots: 0
});

// Only while data is the smallest limit: memory or the policy below it, or
// data at or above the operator's own number, is not data's doing.
it.each([
  [withData(10, 9, 12, 2), 'Your limit is 10 seats. Monthly data allows 2 seats.'],
  [withData(10, 2, 12, 2), 'Your limit is 10 seats. Monthly data allows 2 seats.'],
  [withData(3, 9, 12, 0), 'Your limit is 3 seats. Monthly data allows 0 seats.'],
  [withData(10, 1, 12, 2), null],
  [withData(10, 9, 1, 2), null],
  [withData(2, 9, 12, 2), null],
  [withData(2, 9, 12, 5), null],
  [withData(null, 9, 12, 2), null],
  [withData(10, 9, 12, null), null],
  // CPU below the data limit is not data's doing.
  [{ ...withData(10, 9, 12, 2), cpu_max_seats: 1 }, null],
  [
    { ...withData(10, 9, 12, 2), cpu_max_seats: 2 },
    'Your limit is 10 seats. Monthly data allows 2 seats.'
  ],
  // Nor is the disk limit below it.
  [{ ...withData(10, 9, 12, 2), disk_max_seats: 1 }, null],
  [
    { ...withData(10, 9, 12, 2), disk_max_seats: 6 },
    'Your limit is 10 seats. Monthly data allows 2 seats.'
  ],
  // Nor are fewer unlocked seats.
  [{ ...withData(10, 9, 12, 2), unlock_max_seats: 1 }, null],
  [
    { ...withData(10, 9, 12, 2), unlock_max_seats: 3 },
    'Your limit is 10 seats. Monthly data allows 2 seats.'
  ]
])('should describe the data limit of %o as %j', (capacity, expected) => {
  expect(describeDataLimit(capacity)).toBe(expected);
});

it('should not explain the data limit for an automatic limit', async () => {
  storedMaxSeats = null;
  dataMaxSeats = 2;
  mockDaemon();
  renderForm();

  await screen.findByText(
    'Up to 2 seats for this host now. Memory allows 9 seats, monthly data 2 seats.'
  );
  expect(screen.queryByText(/Monthly data allows/)).toBeNull();
});

it('should switch an operator limit to automatic', async () => {
  const adminCall = mockDaemon();
  renderForm();
  const automatic = await screen.findByLabelText('Automatic');

  expect(automatic).not.toBeChecked();
  expect(screen.getByLabelText('Maximum active seats')).toHaveValue('4');
  fireEvent.click(automatic);
  fireEvent.click(screen.getByRole('button', { name: 'Save seat limit' }));
  await waitFor(() => expect(adminCall).toHaveBeenCalledWith({ SetCapacity: { max_seats: null } }));
});
