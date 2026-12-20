import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { render, screen } from '@testing-library/react';
import { MemoryRouter, Route, Routes } from 'react-router-dom';
import { vi } from 'vitest';
import { RootLayout } from '../RootLayout';

// The mock panel lazy-loads the mock world in dev mode. This synchronous test
// ends before those imports settle, and Vitest then fails the whole run with
// an EnvironmentTeardownError when they land after teardown. The panel is not
// what this test covers, so it renders nothing here.
vi.mock('@/app/components/mock-panel-mount/MockPanelMount', () => ({
  MockPanelMount: () => null
}));

const renderLayout = () => {
  const client = new QueryClient();
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={['/']}>
        <Routes>
          <Route element={<RootLayout />}>
            <Route index element={<div>root content</div>} />
          </Route>
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>
  );
};

it('should render the routed content in the outlet', () => {
  renderLayout();

  screen.getByText('root content');
});
