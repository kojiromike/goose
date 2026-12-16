import { methods } from '@agentclientprotocol/sdk/unstable';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { getAcpClient } from '../acpConnection';
import {
  acpEnableProvider,
  acpGetProviderDetails,
  acpListProviderDetails,
  acpListProviderModels,
  acpListSettingsProviderDetails,
  acpListSetupProviderDetails,
  acpRefreshProviderDetails,
  acpSetSessionProviderModel,
} from '../providers';

vi.mock('../acpConnection', () => ({
  getAcpClient: vi.fn(),
}));

function selectConfigOption(id: string, currentValue: string) {
  return {
    id,
    name: id,
    type: 'select',
    currentValue,
    options: [],
  };
}

describe('ACP providers', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it('exposes Coding Plan in Desktop setup and refreshes newly discovered models', async () => {
    const entry = providerEntry({
      providerId: 'zai_coding_plan',
      providerName: 'Z.AI Coding Plan',
      providerType: 'Declarative',
      acp: false,
      configKeys: [{ name: 'ZAI_CODING_PLAN_API_KEY', required: true, secret: true }],
    });
    const discovered = {
      ...entry,
      models: [{ id: 'glm-future', name: 'glm-future', recommended: true }],
    };
    const client = {
      goose: {
        providersList_unstable: vi
          .fn()
          .mockResolvedValueOnce({ entries: [entry] })
          .mockResolvedValueOnce({ entries: [entry] })
          .mockResolvedValueOnce({ entries: [discovered] }),
        providersReadinessCheck_unstable: vi.fn().mockResolvedValue({ ready: true }),
        providersInventoryRefresh_unstable: vi
          .fn()
          .mockResolvedValue({ refreshed: ['zai_coding_plan'], skipped: [] }),
      },
    };
    vi.mocked(getAcpClient).mockResolvedValue(
      client as unknown as Awaited<ReturnType<typeof getAcpClient>>
    );

    const setup = await acpListSetupProviderDetails();
    expect(setup[0].metadata.display_name).toBe('Z.AI Coding Plan');
    expect(setup[0].supports_refresh).toBe(true);
    expect(setup[0].metadata.config_keys[0].name).toBe('ZAI_CODING_PLAN_API_KEY');

    const refreshed = await acpRefreshProviderDetails('zai_coding_plan');
    expect(client.goose.providersInventoryRefresh_unstable).toHaveBeenCalledWith({
      providerIds: ['zai_coding_plan'],
    });
    expect(refreshed.provider.metadata.known_models.map((model) => model.name)).toEqual([
      'glm-future',
    ]);
  });

  it('sets thinking effort after provider and model, then returns the final config response', async () => {
    const client = {
      connection: {
        agent: {
          request: vi
            .fn()
            .mockResolvedValueOnce({
              configOptions: [
                selectConfigOption('provider', 'anthropic'),
                selectConfigOption('model', 'provider-default-model'),
              ],
            })
            .mockResolvedValueOnce({
              configOptions: [
                selectConfigOption('provider', 'anthropic'),
                selectConfigOption('model', 'claude-sonnet-4-5'),
              ],
            })
            .mockResolvedValueOnce({
              configOptions: [
                selectConfigOption('provider', 'anthropic'),
                selectConfigOption('model', 'claude-sonnet-4-5'),
                selectConfigOption('thinking_effort', 'high'),
              ],
            }),
        },
      },
    };
    vi.mocked(getAcpClient).mockResolvedValue(
      client as unknown as Awaited<ReturnType<typeof getAcpClient>>
    );

    const applied = await acpSetSessionProviderModel(
      'session-1',
      'anthropic',
      'claude-sonnet-4-5',
      'high'
    );

    expect(client.connection.agent.request).toHaveBeenCalledTimes(3);
    expect(client.connection.agent.request).toHaveBeenNthCalledWith(
      1,
      methods.agent.session.setConfigOption,
      {
        sessionId: 'session-1',
        configId: 'provider',
        value: 'anthropic',
      }
    );
    expect(client.connection.agent.request).toHaveBeenNthCalledWith(
      2,
      methods.agent.session.setConfigOption,
      {
        sessionId: 'session-1',
        configId: 'model',
        value: 'claude-sonnet-4-5',
      }
    );
    expect(client.connection.agent.request).toHaveBeenNthCalledWith(
      3,
      methods.agent.session.setConfigOption,
      {
        sessionId: 'session-1',
        configId: 'thinking_effort',
        value: 'high',
      }
    );
    expect(applied).toEqual({
      providerId: 'anthropic',
      modelId: 'claude-sonnet-4-5',
      thinkingEffort: { value: 'high', label: 'high' },
    });
  });

  it('rechecks an uninstalled ACP adapter without trying to start it', async () => {
    const entry = providerEntry({ configured: false, available: false });
    const client = {
      goose: {
        providersList_unstable: vi.fn().mockResolvedValue({ entries: [entry] }),
        providersReadinessCheck_unstable: vi.fn(),
        providersInventoryRefresh_unstable: vi.fn(),
      },
    };
    vi.mocked(getAcpClient).mockResolvedValue(
      client as unknown as Awaited<ReturnType<typeof getAcpClient>>
    );

    const result = await acpRefreshProviderDetails('claude-acp');

    expect(result.provider.is_configured).toBe(false);
    expect(result.connectionChecked).toBe(false);
    expect(client.goose.providersInventoryRefresh_unstable).not.toHaveBeenCalled();
    expect(client.goose.providersReadinessCheck_unstable).not.toHaveBeenCalled();
  });

  it('keeps compatibility providers in inventory but omits them from setup lists', async () => {
    const replacement = providerEntry();
    const deprecated = providerEntry({
      providerId: 'claude-code',
      visibleInSetup: false,
      deprecated: true,
      replacement: 'claude-acp',
    });
    const hidden = providerEntry({
      providerId: 'internal-provider',
      visibleInSetup: false,
      configured: false,
    });
    const client = {
      goose: {
        providersList_unstable: vi
          .fn()
          .mockImplementation(({ providerIds }: { providerIds?: string[] }) => ({
            entries: providerIds?.length ? [deprecated] : [replacement, deprecated, hidden],
          })),
      },
    };
    vi.mocked(getAcpClient).mockResolvedValue(
      client as unknown as Awaited<ReturnType<typeof getAcpClient>>
    );

    expect((await acpListProviderDetails()).map((provider) => provider.name)).toEqual([
      'claude-acp',
      'claude-code',
      'internal-provider',
    ]);
    expect((await acpListSetupProviderDetails()).map((provider) => provider.name)).toEqual([
      'claude-acp',
    ]);
    expect((await acpListSettingsProviderDetails()).map((provider) => provider.name)).toEqual([
      'claude-acp',
      'claude-code',
    ]);
    expect((await acpGetProviderDetails('claude-code')).replacement).toBe('claude-acp');
  });

  it('uses the explicit ACP capability instead of provider id', async () => {
    const custom = providerEntry({
      providerId: 'custom_example-acp',
      providerType: 'Custom',
      acp: false,
    });
    const agent = providerEntry({ providerId: 'cursor-agent', acp: false });
    const acp = providerEntry({ providerId: 'pi-acp', acp: true });
    const client = {
      goose: {
        providersList_unstable: vi.fn().mockResolvedValue({ entries: [custom, agent, acp] }),
      },
    };
    vi.mocked(getAcpClient).mockResolvedValue(
      client as unknown as Awaited<ReturnType<typeof getAcpClient>>
    );

    const providers = await acpListProviderDetails();

    expect(providers.map((provider) => provider.uses_acp)).toEqual([false, false, true]);
  });

  it('probes an installed ACP adapter and returns its refreshed models', async () => {
    const installed = providerEntry({ configured: true, refreshing: false });
    const refreshed = providerEntry({
      configured: true,
      refreshing: false,
      models: [{ id: 'claude-sonnet', name: 'Claude Sonnet', recommended: true }],
    });
    const client = {
      goose: {
        providersList_unstable: vi
          .fn()
          .mockResolvedValueOnce({ entries: [installed] })
          .mockResolvedValueOnce({ entries: [refreshed] }),
        providersReadinessCheck_unstable: vi.fn().mockResolvedValue({
          providerId: 'claude-acp',
          ready: true,
        }),
        providersInventoryRefresh_unstable: vi.fn().mockResolvedValue({
          refreshed: ['claude-acp'],
          skipped: [],
        }),
      },
    };
    vi.mocked(getAcpClient).mockResolvedValue(
      client as unknown as Awaited<ReturnType<typeof getAcpClient>>
    );

    const result = await acpRefreshProviderDetails('claude-acp');

    expect(result.connectionChecked).toBe(true);
    expect(result.provider.metadata.known_models).toEqual([
      { name: 'claude-sonnet', context_limit: undefined, reasoning: undefined },
    ]);
  });

  it('waits for first-time ACP model discovery after enabling the provider', async () => {
    const available = providerEntry({ configured: false });
    const refreshed = providerEntry({
      configured: true,
      models: [{ id: 'claude-sonnet', name: 'Claude Sonnet', recommended: true }],
    });
    const client = {
      goose: {
        providersConfigSave_unstable: vi.fn().mockResolvedValue({ status: {} }),
        providersList_unstable: vi
          .fn()
          .mockResolvedValueOnce({ entries: [available] })
          .mockResolvedValueOnce({ entries: [available] })
          .mockResolvedValueOnce({
            entries: [{ ...available, configured: true, refreshing: true }],
          })
          .mockResolvedValueOnce({ entries: [refreshed] }),
        providersReadinessCheck_unstable: vi.fn().mockResolvedValue({
          providerId: 'claude-acp',
          ready: true,
        }),
        providersInventoryRefresh_unstable: vi.fn().mockResolvedValueOnce({
          refreshed: [],
          skipped: [{ providerId: 'claude-acp', reason: 'not_configured' }],
        }),
      },
    };
    vi.mocked(getAcpClient).mockResolvedValue(
      client as unknown as Awaited<ReturnType<typeof getAcpClient>>
    );

    const checked = await acpRefreshProviderDetails('claude-acp');
    const enabled = await acpEnableProvider('claude-acp');

    expect(checked.provider.is_configured).toBe(false);
    expect(checked.provider.metadata.known_models).toEqual([]);
    expect(client.goose.providersConfigSave_unstable).toHaveBeenCalledWith({
      providerId: 'claude-acp',
      fields: [],
    });
    expect(client.goose.providersInventoryRefresh_unstable).toHaveBeenCalledTimes(1);
    expect(client.goose.providersList_unstable).toHaveBeenCalledWith({
      providerIds: ['claude-acp'],
    });
    expect(enabled.is_configured).toBe(true);
    expect(enabled.metadata.known_models).toEqual([
      { name: 'claude-sonnet', context_limit: undefined, reasoning: undefined },
    ]);
  });

  it('surfaces an ACP authentication failure without using model refresh as readiness', async () => {
    const installed = providerEntry({ configured: true });
    const client = {
      goose: {
        providersList_unstable: vi.fn().mockResolvedValue({ entries: [installed] }),
        providersReadinessCheck_unstable: vi.fn().mockResolvedValue({
          providerId: 'claude-acp',
          ready: false,
          error: 'OAuth session expired',
        }),
        providersInventoryRefresh_unstable: vi.fn(),
      },
    };
    vi.mocked(getAcpClient).mockResolvedValue(
      client as unknown as Awaited<ReturnType<typeof getAcpClient>>
    );

    const result = await acpRefreshProviderDetails('claude-acp');

    expect(result.connectionChecked).toBe(true);
    expect(result.readinessError).toBe('OAuth session expired');
    expect(client.goose.providersInventoryRefresh_unstable).not.toHaveBeenCalled();
  });

  it('stops polling provider inventory when the setup screen closes', async () => {
    const installed = providerEntry({ configured: true });
    const refreshing = providerEntry({ configured: true, refreshing: true });
    const client = {
      goose: {
        providersList_unstable: vi
          .fn()
          .mockResolvedValueOnce({ entries: [installed] })
          .mockResolvedValue({ entries: [refreshing] }),
        providersReadinessCheck_unstable: vi.fn().mockResolvedValue({
          providerId: 'claude-acp',
          ready: true,
        }),
        providersInventoryRefresh_unstable: vi.fn().mockResolvedValue({
          refreshed: ['claude-acp'],
          skipped: [],
        }),
      },
    };
    vi.mocked(getAcpClient).mockResolvedValue(
      client as unknown as Awaited<ReturnType<typeof getAcpClient>>
    );
    const controller = new AbortController();

    const refresh = acpRefreshProviderDetails('claude-acp', controller.signal);
    await vi.waitFor(() => expect(client.goose.providersList_unstable).toHaveBeenCalledTimes(2));
    controller.abort();

    await expect(refresh).rejects.toMatchObject({ name: 'AbortError' });
    expect(client.goose.providersList_unstable).toHaveBeenCalledTimes(2);
  });

  describe('acpListProviderModels', () => {
    it('unions live supported models with the inventory cache, live ids first', async () => {
      const client = {
        goose: {
          providersList_unstable: vi.fn().mockResolvedValue({
            entries: [
              {
                providerId: 'anthropic',
                models: [
                  { id: 'claude-opus-4-7', name: 'Claude Opus 4.7', contextLimit: 200000, reasoning: true },
                  { id: 'claude-sonnet-4-5', name: 'Claude Sonnet 4.5', contextLimit: 200000 },
                ],
              },
            ],
          }),
          // Live list omits a cached model (sonnet-4-5) and adds one the cache never had (opus-5).
          providersSupportedModelsList_unstable: vi
            .fn()
            .mockResolvedValue({ providerId: 'anthropic', models: ['claude-opus-5', 'claude-opus-4-7'] }),
        },
      };
      vi.mocked(getAcpClient).mockResolvedValue(
        client as unknown as Awaited<ReturnType<typeof getAcpClient>>
      );

      const models = await acpListProviderModels('anthropic');

      // Live ids lead in their advertised order; the live-only model appears with a synthetic
      // entry; cached metadata is grafted onto matching ids; cached-only models are appended.
      expect(models).toEqual([
        { id: 'claude-opus-5', name: 'claude-opus-5' },
        { id: 'claude-opus-4-7', name: 'Claude Opus 4.7', contextLimit: 200000, reasoning: true },
        { id: 'claude-sonnet-4-5', name: 'Claude Sonnet 4.5', contextLimit: 200000 },
      ]);
    });

    it('falls back to the inventory cache when live discovery fails', async () => {
      const inventory = [
        { id: 'claude-sonnet-4-5', name: 'Claude Sonnet 4.5', contextLimit: 200000 },
      ];
      const client = {
        goose: {
          providersList_unstable: vi
            .fn()
            .mockResolvedValue({ entries: [{ providerId: 'anthropic', models: inventory }] }),
          providersSupportedModelsList_unstable: vi
            .fn()
            .mockRejectedValue(new Error('adapter unavailable')),
        },
      };
      vi.mocked(getAcpClient).mockResolvedValue(
        client as unknown as Awaited<ReturnType<typeof getAcpClient>>
      );

      const models = await acpListProviderModels('anthropic');

      expect(models).toEqual(inventory);
    });

    it('falls back to the inventory cache when live discovery stalls past the timeout', async () => {
      vi.useFakeTimers();
      try {
        const inventory = [
          { id: 'claude-sonnet-4-5', name: 'Claude Sonnet 4.5', contextLimit: 200000 },
        ];
        const client = {
          goose: {
            providersList_unstable: vi
              .fn()
              .mockResolvedValue({ entries: [{ providerId: 'anthropic', models: inventory }] }),
            // Never resolves — simulates a provider that accepts the request but hangs.
            providersSupportedModelsList_unstable: vi.fn().mockReturnValue(new Promise(() => {})),
          },
        };
        vi.mocked(getAcpClient).mockResolvedValue(
          client as unknown as Awaited<ReturnType<typeof getAcpClient>>
        );

        const promise = acpListProviderModels('anthropic');
        await vi.runAllTimersAsync();

        await expect(promise).resolves.toEqual(inventory);
      } finally {
        vi.useRealTimers();
      }
    });

    it('unions live models for agent-category providers regardless of id', async () => {
      const client = {
        goose: {
          providersList_unstable: vi.fn().mockResolvedValue({
            entries: [
              {
                providerId: 'claude-acp',
                category: 'agent',
                models: [{ id: 'sonnet', name: 'Sonnet' }],
              },
            ],
          }),
          providersSupportedModelsList_unstable: vi
            .fn()
            .mockResolvedValue({ providerId: 'claude-acp', models: ['opus[1m]', 'sonnet'] }),
        },
      };
      vi.mocked(getAcpClient).mockResolvedValue(
        client as unknown as Awaited<ReturnType<typeof getAcpClient>>
      );

      const models = await acpListProviderModels('claude-acp');

      expect(models).toEqual([
        { id: 'opus[1m]', name: 'opus[1m]' },
        { id: 'sonnet', name: 'Sonnet' },
      ]);
    });

    it('unions live models for the pre-ACP claude-code provider', async () => {
      const client = {
        goose: {
          providersList_unstable: vi.fn().mockResolvedValue({
            // Absent from the curated setup catalog, so its category falls back to 'model'
            // and its inventory has no static models.
            entries: [{ providerId: 'claude-code', category: 'model', models: [] }],
          }),
          providersSupportedModelsList_unstable: vi
            .fn()
            .mockResolvedValue({ providerId: 'claude-code', models: ['opus', 'sonnet'] }),
        },
      };
      vi.mocked(getAcpClient).mockResolvedValue(
        client as unknown as Awaited<ReturnType<typeof getAcpClient>>
      );

      const models = await acpListProviderModels('claude-code');

      expect(models).toEqual([
        { id: 'opus', name: 'opus' },
        { id: 'sonnet', name: 'sonnet' },
      ]);
    });

    it('does not union live models for non-allowlisted model providers', async () => {
      const inventory = [{ id: 'gpt-5', name: 'GPT-5', contextLimit: 400000 }];
      const supportedModels = vi.fn();
      const client = {
        goose: {
          providersList_unstable: vi.fn().mockResolvedValue({
            entries: [{ providerId: 'openai', category: 'model', models: inventory }],
          }),
          // OpenAI's raw /models lists embeddings/audio/image models, so it must not be unioned.
          providersSupportedModelsList_unstable: supportedModels,
        },
      };
      vi.mocked(getAcpClient).mockResolvedValue(
        client as unknown as Awaited<ReturnType<typeof getAcpClient>>
      );

      const models = await acpListProviderModels('openai');

      expect(models).toEqual(inventory);
      // Live discovery is skipped entirely for filtered model providers.
      expect(supportedModels).not.toHaveBeenCalled();
    });
  });
});

function providerEntry(overrides: Record<string, unknown> = {}) {
  return {
    providerId: 'claude-acp',
    providerName: 'Claude Code',
    description: 'Use Claude Code through ACP',
    defaultModel: 'current',
    configured: true,
    available: true,
    providerType: 'Builtin',
    acp: true,
    visibleInSetup: true,
    deprecated: false,
    configKeys: [],
    setupSteps: [],
    supportsRefresh: true,
    refreshing: false,
    models: [],
    stale: false,
    ...overrides,
  };
}
