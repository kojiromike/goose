import { describe, it, expect, vi, beforeEach } from 'vitest';
import { fireEvent, render, type RenderOptions, screen, waitFor } from '@testing-library/react';
import ModelsBottomBar from './ModelsBottomBar';
import type { LatestDecisions } from '../../../../utils/routedModel';
import { IntlTestWrapper } from '../../../../i18n/test-utils';

const renderWithIntl = (ui: React.ReactElement, options?: RenderOptions) =>
  render(ui, { wrapper: IntlTestWrapper, ...options });

const createDropdownRef = (): React.RefObject<HTMLDivElement> =>
  ({ current: document.createElement('div') }) as React.RefObject<HTMLDivElement>;

let mockCurrentModel: string | null = 'config-model';
let mockCurrentProvider: string | null = 'config-provider';
const mockGetProviders = vi.fn();
const mockOnModelChanged = vi.fn();
const mockPreventCloseAutoFocus = vi.fn();
const mockChangeModel = vi.fn();

vi.mock('../../../ModelAndProviderContext', () => ({
  useModelAndProvider: () => ({
    currentModel: mockCurrentModel,
    currentProvider: mockCurrentProvider,
    changeModel: mockChangeModel,
  }),
}));

vi.mock('../../../../acp/providers', () => ({
  acpReadThinkingEffort: vi.fn().mockResolvedValue(null),
}));

const mockReadDefaultLlmBackend = vi.fn();
const mockReadLlmBackend = vi.fn();

vi.mock('../../../../acp/llmBackend', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../../../acp/llmBackend')>()),
  acpReadDefaultLlmBackend: (provider: string) => mockReadDefaultLlmBackend(provider),
  acpReadLlmBackend: (sessionId: string) => mockReadLlmBackend(sessionId),
}));

vi.mock('../../../ConfigContext', () => ({
  useConfig: () => ({
    getProviders: mockGetProviders,
  }),
}));

vi.mock('../modelInterface', () => ({
  getProviderMetadata: vi.fn().mockResolvedValue({ display_name: 'Config Provider' }),
  fetchModelReasoning: vi.fn().mockResolvedValue(null),
}));

vi.mock('../predefinedModelsUtils', () => ({
  getModelDisplayName: (model: string) => `Display ${model}`,
}));

vi.mock('../../../ui/dropdown-menu', () => ({
  DropdownMenu: ({
    children,
    open,
    onOpenChange,
  }: {
    children: React.ReactNode;
    open: boolean;
    onOpenChange: (open: boolean) => void;
  }) => (
    <div data-testid="model-menu" data-open={open}>
      <button onClick={() => onOpenChange(true)}>Open model menu</button>
      {children}
    </div>
  ),
  DropdownMenuTrigger: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
  DropdownMenuContent: ({
    children,
    onCloseAutoFocus,
  }: {
    children: React.ReactNode;
    onCloseAutoFocus?: (event: Pick<Event, 'preventDefault'>) => void;
  }) => (
    <div>
      <button onClick={() => onCloseAutoFocus?.({ preventDefault: mockPreventCloseAutoFocus })}>
        Complete model menu close
      </button>
      {children}
    </div>
  ),
  DropdownMenuItem: ({
    children,
    onSelect,
    onClick,
  }: {
    children: React.ReactNode;
    onSelect?: () => void;
    onClick?: () => void;
  }) => <button onClick={onSelect ?? onClick}>{children}</button>,
  DropdownMenuSeparator: () => null,
}));

vi.mock('../subcomponents/SwitchModelModal', () => ({
  SwitchModelModal: () => <div data-testid="switch-model-modal" />,
}));

vi.mock('../../localInference/ModelSettingsPanel', () => ({
  ModelSettingsPanel: () => null,
}));

vi.mock('../../../ui/scroll-area', () => ({
  ScrollArea: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
}));

describe('ModelsBottomBar', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockCurrentModel = 'config-model';
    mockCurrentProvider = 'config-provider';
    mockGetProviders.mockResolvedValue([]);
    mockReadDefaultLlmBackend.mockResolvedValue({ supported: false, options: [] });
    mockReadLlmBackend.mockResolvedValue({ supported: false, options: [] });
  });

  it('shows a loading placeholder while the active session model is still loading', async () => {
    renderWithIntl(
      <ModelsBottomBar
        sessionId="session-123"
        dropdownRef={createDropdownRef()}
        setView={vi.fn()}
        onModelChanged={mockOnModelChanged}
        sessionLoaded={false}
        disabled={false}
      />
    );

    expect(screen.getByTestId('model-loading-state')).toHaveTextContent('Loading model...');
  });

  it('shows the active session model once the session has loaded', async () => {
    renderWithIntl(
      <ModelsBottomBar
        sessionId="session-123"
        dropdownRef={createDropdownRef()}
        setView={vi.fn()}
        sessionModel="session-model"
        sessionProvider="session-provider"
        onModelChanged={mockOnModelChanged}
        sessionLoaded={true}
        disabled={false}
      />
    );

    expect(screen.getByText('session-model')).toBeInTheDocument();
    expect(screen.queryByTestId('model-loading-state')).not.toBeInTheDocument();
  });

  it('shows the configured model when there is no active session', async () => {
    renderWithIntl(
      <ModelsBottomBar
        sessionId={null}
        dropdownRef={createDropdownRef()}
        setView={vi.fn()}
        onModelChanged={mockOnModelChanged}
        disabled={false}
      />
    );

    expect(screen.getByText('config-model')).toBeInTheDocument();
    expect(screen.queryByTestId('model-loading-state')).not.toBeInTheDocument();
  });

  it('shows the provider before the model on the model button', () => {
    renderWithIntl(
      <ModelsBottomBar
        sessionId="session-123"
        dropdownRef={createDropdownRef()}
        setView={vi.fn()}
        sessionModel="session-model"
        sessionProvider="session-provider"
        onModelChanged={mockOnModelChanged}
        sessionLoaded={true}
        disabled={false}
      />
    );

    const label = screen.getByTitle('session-provider/session-model');
    expect(label).toHaveTextContent('session-provider/session-model');
  });

  it('shows the thinking effort beside the model', () => {
    renderWithIntl(
      <ModelsBottomBar
        sessionId="session-123"
        dropdownRef={createDropdownRef()}
        setView={vi.fn()}
        sessionModel="session-model"
        sessionProvider="session-provider"
        onModelChanged={mockOnModelChanged}
        sessionLoaded={true}
        thinkingEffort={{ value: 'xhigh', label: 'Extra high' }}
        disabled={false}
      />
    );

    expect(screen.getByTestId('thinking-effort-label')).toHaveTextContent('Extra high');
  });

  const decidedBar = (decisions: LatestDecisions | null) => (
    <ModelsBottomBar
      sessionId="session-123"
      dropdownRef={createDropdownRef()}
      setView={vi.fn()}
      sessionModel="session-model"
      sessionProvider="session-provider"
      latestInference={{
        provider: 'session-provider',
        requestedModel: decisions?.model?.applied ? decisions.model.name : 'session-model',
      }}
      decisions={decisions}
      onModelChanged={mockOnModelChanged}
      sessionLoaded={true}
      disabled={false}
    />
  );

  it('names the routed model when routing picked another one for the last reply', () => {
    const { rerender } = renderWithIntl(
      decidedBar({ model: { name: 'small-model', applied: true }, suggestedEffort: null })
    );

    expect(screen.getByText('Display small-model')).toBeInTheDocument();
    expect(screen.getByTestId('routed-model-label')).toHaveTextContent('routed');

    rerender(<IntlTestWrapper>{decidedBar(null)}</IntlTestWrapper>);

    expect(screen.queryByTestId('routed-model-label')).not.toBeInTheDocument();
    expect(screen.getByText('session-model')).toBeInTheDocument();
  });

  it('shows suggested model and effort beside the chat model without replacing it', () => {
    const { rerender } = renderWithIntl(
      decidedBar({ model: { name: 'small-model', applied: false }, suggestedEffort: 'low' })
    );

    expect(screen.getByText('session-model')).toBeInTheDocument();
    expect(screen.getByTestId('decision-suggestion-label')).toHaveTextContent(
      'router: Display small-model, low'
    );
    expect(screen.queryByTestId('routed-model-label')).not.toBeInTheDocument();

    rerender(
      <IntlTestWrapper>{decidedBar({ model: null, suggestedEffort: 'max' })}</IntlTestWrapper>
    );

    expect(screen.getByTestId('decision-suggestion-label')).toHaveTextContent('router: max');
  });

  it('hides the thinking effort when it is off or unknown', () => {
    const { rerender } = renderWithIntl(
      <ModelsBottomBar
        sessionId="session-123"
        dropdownRef={createDropdownRef()}
        setView={vi.fn()}
        sessionModel="session-model"
        sessionProvider="session-provider"
        onModelChanged={mockOnModelChanged}
        sessionLoaded={true}
        thinkingEffort={{ value: 'off', label: 'off' }}
        disabled={false}
      />
    );
    expect(screen.queryByTestId('thinking-effort-label')).toBeNull();
    rerender(
      <IntlTestWrapper>
        <ModelsBottomBar
          sessionId="session-123"
          dropdownRef={createDropdownRef()}
          setView={vi.fn()}
          sessionModel="session-model"
          sessionProvider="session-provider"
          onModelChanged={mockOnModelChanged}
          sessionLoaded={true}
          thinkingEffort={null}
          disabled={false}
        />
      </IntlTestWrapper>
    );
    expect(screen.queryByTestId('thinking-effort-label')).toBeNull();
  });

  it('keeps the provider and the model in separate isolated parts of the button', () => {
    renderWithIntl(
      <ModelsBottomBar
        sessionId="session-123"
        dropdownRef={createDropdownRef()}
        setView={vi.fn()}
        sessionModel="session-model"
        sessionProvider="session-provider"
        onModelChanged={mockOnModelChanged}
        sessionLoaded={true}
        disabled={false}
      />
    );

    const parts = screen.getByTitle('session-provider/session-model').querySelectorAll('bdi');
    expect([...parts].map((part) => [part.textContent, part.getAttribute('dir')])).toEqual([
      ['session-provider', 'auto'],
      ['session-model', 'auto'],
    ]);
  });

  it('shows the configured provider and model when there is no active session', () => {
    renderWithIntl(
      <ModelsBottomBar
        sessionId={null}
        dropdownRef={createDropdownRef()}
        setView={vi.fn()}
        onModelChanged={mockOnModelChanged}
        disabled={false}
      />
    );

    expect(screen.getByTitle('config-provider/config-model')).toHaveTextContent(
      'config-provider/config-model'
    );
  });

  it('shows no provider before the select model placeholder', () => {
    mockCurrentModel = null;
    renderWithIntl(
      <ModelsBottomBar
        sessionId={null}
        dropdownRef={createDropdownRef()}
        setView={vi.fn()}
        onModelChanged={mockOnModelChanged}
        disabled={false}
      />
    );

    expect(screen.getAllByText('Select Model').length).toBeGreaterThan(0);
    expect(screen.queryByText(/config-provider\//)).not.toBeInTheDocument();
  });

  it('opens model overlays after the menu closes with the appropriate focus behavior', () => {
    renderWithIntl(
      <ModelsBottomBar
        sessionId="session-123"
        dropdownRef={createDropdownRef()}
        setView={vi.fn()}
        sessionModel="local-model"
        sessionProvider="local"
        onModelChanged={mockOnModelChanged}
        sessionLoaded={true}
        disabled={false}
      />
    );

    fireEvent.click(screen.getByRole('button', { name: 'Open model menu' }));
    expect(screen.getByTestId('model-menu')).toHaveAttribute('data-open', 'true');

    fireEvent.click(screen.getByRole('button', { name: 'Local Model Settings' }));
    expect(screen.getByTestId('model-menu')).toHaveAttribute('data-open', 'false');
    expect(
      screen.queryByRole('heading', { name: 'Local Model Settings — Display local-model' })
    ).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: 'Complete model menu close' }));
    expect(
      screen.getByRole('heading', { name: 'Local Model Settings — Display local-model' })
    ).toBeInTheDocument();
    expect(mockPreventCloseAutoFocus).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole('button', { name: '×' }));
    fireEvent.click(screen.getByRole('button', { name: 'Open model menu' }));
    fireEvent.click(screen.getByRole('button', { name: 'Change Model' }));
    expect(screen.getByTestId('model-menu')).toHaveAttribute('data-open', 'false');
    expect(screen.queryByTestId('switch-model-modal')).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: 'Complete model menu close' }));
    expect(screen.getByTestId('switch-model-modal')).toBeInTheDocument();
    expect(mockPreventCloseAutoFocus).toHaveBeenCalledOnce();
  });

  it('keeps a pick made before any chat exists for the next chat instead of saving a default', async () => {
    vi.mocked(window.electron.getSetting).mockImplementation((key: string) =>
      Promise.resolve(
        key === 'recentModels' ? [{ provider: 'other-provider', model: 'other-model' }] : undefined
      )
    );
    const onNextChatModelChange = vi.fn();

    renderWithIntl(
      <ModelsBottomBar
        sessionId={null}
        dropdownRef={createDropdownRef()}
        setView={vi.fn()}
        onModelChanged={mockOnModelChanged}
        onNextChatModelChange={onNextChatModelChange}
        disabled={false}
      />
    );

    fireEvent.click(await screen.findByText(/Display other-model/));

    await waitFor(() =>
      expect(onNextChatModelChange).toHaveBeenCalledWith({
        name: 'other-model',
        provider: 'other-provider',
      })
    );
    expect(mockChangeModel).not.toHaveBeenCalled();
    expect(mockOnModelChanged).toHaveBeenCalledWith({
      model: 'other-model',
      provider: 'other-provider',
    });
  });

  it('shows the backend a new chat starts on before any chat exists', async () => {
    mockReadDefaultLlmBackend.mockResolvedValue({
      supported: true,
      active: 'second_account',
      selected: 'anthropic',
      appliesNextSession: false,
      options: [
        { id: 'anthropic', label: 'Anthropic API', configured: true },
        { id: 'second_account', label: 'Anthropic API (second account)', configured: true },
      ],
    });

    renderWithIntl(
      <ModelsBottomBar
        sessionId={null}
        dropdownRef={createDropdownRef()}
        setView={vi.fn()}
        onModelChanged={mockOnModelChanged}
        disabled={false}
      />
    );

    fireEvent.click(screen.getByRole('button', { name: 'Open model menu' }));

    expect(await screen.findByTestId('next-chat-backend')).toHaveTextContent(
      'Anthropic API (second account)'
    );
    expect(mockReadDefaultLlmBackend).toHaveBeenCalledWith('config-provider');
    expect(mockReadLlmBackend).not.toHaveBeenCalled();
    expect(screen.queryByRole('button', { name: /^Anthropic API$/ })).not.toBeInTheDocument();
  });
});
