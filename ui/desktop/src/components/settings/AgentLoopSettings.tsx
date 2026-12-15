import { type ReactNode, useEffect, useState } from 'react';
import { useConfig } from '../ConfigContext';
import { Button } from '../ui/button';
import { Input } from '../ui/input';
import { Card, CardContent, CardHeader, CardTitle } from '../ui/card';
import { defineMessages, useIntl } from '../../i18n';
import { hasConfiguredSecret } from '../../acp/config';

const i18n = defineMessages({
  title: {
    id: 'settings.agentLoop.title',
    defaultMessage: 'Agent Loop',
  },
  operationsHeading: {
    id: 'settings.agentLoop.operations.heading',
    defaultMessage: 'Configurable operations',
  },
  enableOperation: {
    id: 'settings.agentLoop.operations.enable',
    defaultMessage: 'Enable {operation}',
  },
  slashCommandsTitle: {
    id: 'settings.agentLoop.operations.slashCommands.title',
    defaultMessage: 'Slash commands',
  },
  slashCommandsDescription: {
    id: 'settings.agentLoop.operations.slashCommands.description',
    defaultMessage: 'Recognizes commands such as /compact, /skills, and recipe shortcuts.',
  },
  decisionModelTitle: {
    id: 'settings.agentLoop.operations.decisionModel.title',
    defaultMessage: 'Decision model',
  },
  decisionModelDescription: {
    id: 'settings.agentLoop.operations.decisionModel.description',
    defaultMessage:
      'The fast classifier that automatic thinking effort and model routing consult before each request. Request text is sent to the vendor you choose; skill and recipe slash commands include their expanded local instructions.',
  },
  decisionSuggestOnlyLabel: {
    id: 'settings.agentLoop.operations.decisionModel.suggestOnly.label',
    defaultMessage:
      'Suggest only: record and show the model and thinking effort the decision model would pick, in every chat including ACP agents, but keep each chat on its own model and effort.',
  },
  acpCoveredBySuggestOnly: {
    id: 'settings.agentLoop.operations.acpCoveredBySuggestOnly',
    defaultMessage:
      'Suggest only is on, so ACP agents already get suggestions and nothing is applied. This takes effect once Suggest only is off.',
  },
  decisionVendorLabel: {
    id: 'settings.agentLoop.operations.decisionModel.vendor.label',
    defaultMessage: 'Vendor',
  },
  decisionVendorTypesafe: {
    id: 'settings.agentLoop.operations.decisionModel.vendor.typesafe',
    defaultMessage: 'TypeSafe Jev',
  },
  decisionVendorSubq: {
    id: 'settings.agentLoop.operations.decisionModel.vendor.subq',
    defaultMessage: 'SubQ Snap',
  },
  subqApiKeyLabel: {
    id: 'settings.agentLoop.operations.decisionModel.subqApiKey.label',
    defaultMessage: 'SubQ API key',
  },
  modelRoutingTitle: {
    id: 'settings.agentLoop.operations.modelRouting.title',
    defaultMessage: 'Model routing',
  },
  modelRoutingDescription: {
    id: 'settings.agentLoop.operations.modelRouting.optInDescription',
    defaultMessage:
      'Uses the decision model to pick, for each request, the least capable model from GOOSE_MODEL_ROUTING_MODELS in config.yaml that can handle it. ACP agents are routed only when the option below is on.',
  },
  modelRoutingAcpLabel: {
    id: 'settings.agentLoop.operations.modelRouting.acp.label',
    defaultMessage:
      'Also route ACP agents such as claude-acp. Each switch rereads the chat without prompt caching; off keeps those chats on their own model.',
  },
  autoEffortAcpLabel: {
    id: 'settings.agentLoop.operations.autoEffort.acp.label',
    defaultMessage:
      'Also choose effort for ACP agents such as claude-acp, from the levels the agent offers. Off keeps those chats on their own effort.',
  },
  autoEffortTitle: {
    id: 'settings.agentLoop.operations.autoEffort.title',
    defaultMessage: 'Automatic thinking effort',
  },
  autoEffortDescription: {
    id: 'settings.agentLoop.operations.autoEffort.decisionModelDescription',
    defaultMessage: 'Uses the decision model to choose the thinking effort for each request.',
  },
  typesafeApiKeyLabel: {
    id: 'settings.agentLoop.operations.autoEffort.apiKey.label',
    defaultMessage: 'TypeSafe API key',
  },
  typesafeApiKeyPlaceholder: {
    id: 'settings.agentLoop.operations.autoEffort.apiKey.placeholder',
    defaultMessage: 'Enter API key',
  },
  apiKeyConfigured: {
    id: 'settings.agentLoop.operations.autoEffort.apiKey.configured',
    defaultMessage: 'Configured',
  },
  saveApiKey: {
    id: 'settings.agentLoop.operations.autoEffort.apiKey.save',
    defaultMessage: 'Save key',
  },
  removeApiKey: {
    id: 'settings.agentLoop.operations.autoEffort.apiKey.remove',
    defaultMessage: 'Remove key',
  },
  maxTurnsTitle: {
    id: 'settings.agentLoop.operations.maxTurns.title',
    defaultMessage: 'Max turns',
  },
  maxTurnsDescription: {
    id: 'settings.agentLoop.operations.maxTurns.description',
    defaultMessage: 'Stops autonomous work and asks the user before continuing.',
  },
  contextCompactionTitle: {
    id: 'settings.agentLoop.operations.contextCompaction.title',
    defaultMessage: 'Context compaction',
  },
  contextCompactionDescription: {
    id: 'settings.agentLoop.operations.contextCompaction.description',
    defaultMessage: 'Summarizes conversation history before the context window fills.',
  },
  toolPairCompactionTitle: {
    id: 'settings.agentLoop.operations.toolPairCompaction.title',
    defaultMessage: 'Tool pair compaction',
  },
  toolPairCompactionDescription: {
    id: 'settings.agentLoop.operations.toolPairCompaction.description',
    defaultMessage:
      'Summarizes older tool requests and responses to save context. The cutoff is automatic when blank.',
  },
  recipeRetryTitle: {
    id: 'settings.agentLoop.operations.recipeRetry.title',
    defaultMessage: 'Recipe retry',
  },
  recipeRetryDescription: {
    id: 'settings.agentLoop.operations.recipeRetry.description',
    defaultMessage: 'Runs recipe checks again when a configured success check fails.',
  },
  stopHooksTitle: {
    id: 'settings.agentLoop.operations.stopHooks.title',
    defaultMessage: 'Stop hooks',
  },
  stopHooksDescription: {
    id: 'settings.agentLoop.operations.stopHooks.description',
    defaultMessage: 'Lets hooks block completion while preventing endless stop cycles.',
  },
  turnsLabel: {
    id: 'settings.agentLoop.operations.turns.label',
    defaultMessage: 'Turns',
  },
  thresholdLabel: {
    id: 'settings.agentLoop.operations.threshold.label',
    defaultMessage: 'Threshold %',
  },
  tokenLimitLabel: {
    id: 'settings.agentLoop.operations.tokenLimit.label',
    defaultMessage: 'Token limit',
  },
  cutoffLabel: {
    id: 'settings.agentLoop.operations.cutoff.label',
    defaultMessage: 'Cutoff',
  },
  retryTimeoutLabel: {
    id: 'settings.agentLoop.operations.retryTimeout.label',
    defaultMessage: 'Retry timeout',
  },
  failureTimeoutLabel: {
    id: 'settings.agentLoop.operations.failureTimeout.label',
    defaultMessage: 'Failure timeout',
  },
  blockLimitLabel: {
    id: 'settings.agentLoop.operations.blockLimit.label',
    defaultMessage: 'Block limit',
  },
  autoPlaceholder: {
    id: 'settings.agentLoop.operations.auto.placeholder',
    defaultMessage: 'Auto',
  },
});

type DecisionVendor = 'typesafe' | 'subq';

const decisionVendorSecretKey: Record<DecisionVendor, string> = {
  typesafe: 'TYPESAFE_API_KEY',
  subq: 'SUBQ_API_KEY',
};

type NumberSetting =
  | 'maxTurns'
  | 'compactionThreshold'
  | 'compactionTokenLimit'
  | 'toolCallCutoff'
  | 'retryTimeout'
  | 'failureTimeout'
  | 'stopHookBlockCap';

type NumberSettings = Record<NumberSetting, string>;

const defaultNumberSettings: NumberSettings = {
  maxTurns: '1000',
  compactionThreshold: '80',
  compactionTokenLimit: '225000',
  toolCallCutoff: '',
  retryTimeout: '300',
  failureTimeout: '600',
  stopHookBlockCap: '8',
};

function readNumber(value: unknown, fallback: number) {
  return typeof value === 'number' && Number.isFinite(value) ? value : fallback;
}

// Applying a pick to ACP agents is moot while suggest-only applies nothing, so the opt-in
// shows as unavailable rather than looking like ACP agents get no picks at all.
function AcpOptIn({
  label,
  checked,
  disabled,
  coveredNote,
  onChange,
}: {
  label: string;
  checked: boolean;
  disabled: boolean;
  coveredNote: string | null;
  onChange: (checked: boolean) => void;
}) {
  return (
    <div className="flex flex-col gap-1">
      <label className="flex items-center gap-2 text-xs text-text-secondary">
        <input
          type="checkbox"
          checked={checked}
          disabled={disabled || coveredNote !== null}
          onChange={(event) => onChange(event.target.checked)}
          className="h-4 w-4 cursor-pointer rounded border-border-primary accent-bgApp disabled:cursor-not-allowed"
        />
        <span className={coveredNote ? 'opacity-50' : undefined}>{label}</span>
      </label>
      {coveredNote && <p className="ml-6 text-xs text-text-muted">{coveredNote}</p>}
    </div>
  );
}

function OperationRow({
  title,
  description,
  enabled,
  onEnabledChange,
  children,
}: {
  title: string;
  description: string;
  enabled?: boolean;
  onEnabledChange?: (checked: boolean) => void;
  children?: ReactNode;
}) {
  const intl = useIntl();

  return (
    <div className="border-t border-border-primary py-3 first:border-t-0">
      <div className="min-w-0">
        <div className="flex items-center gap-2">
          {enabled !== undefined && onEnabledChange && (
            <input
              type="checkbox"
              aria-label={intl.formatMessage(i18n.enableOperation, { operation: title })}
              checked={enabled}
              onChange={(event) => onEnabledChange(event.target.checked)}
              className="h-4 w-4 cursor-pointer rounded border-border-primary accent-bgApp"
            />
          )}
          <h4 className="text-sm font-medium text-text-primary">{title}</h4>
        </div>
        <p className="mt-0.5 text-xs text-text-secondary">{description}</p>
      </div>
      {children && <div className="mt-3 flex items-center gap-3">{children}</div>}
    </div>
  );
}

function NumberInput({
  label,
  value,
  min,
  max,
  step = 1,
  placeholder,
  disabled = false,
  onChange,
  onBlur,
}: {
  label: string;
  value: string;
  min: number;
  max: number;
  step?: number;
  placeholder?: string;
  disabled?: boolean;
  onChange: (value: string) => void;
  onBlur: () => void;
}) {
  return (
    <label className="flex items-center gap-2 text-xs text-text-secondary">
      <span>{label}</span>
      <Input
        type="number"
        value={value}
        min={min}
        max={max}
        step={step}
        placeholder={placeholder}
        disabled={disabled}
        onChange={(event) => onChange(event.target.value)}
        onBlur={onBlur}
        className="w-24"
      />
    </label>
  );
}

export default function AgentLoopSettings() {
  const intl = useIntl();
  const { read, remove, upsert } = useConfig();
  const [slashCommandsEnabled, setSlashCommandsEnabled] = useState(true);
  const [autoEffortEnabled, setAutoEffortEnabled] = useState(false);
  const [modelRoutingEnabled, setModelRoutingEnabled] = useState(false);
  const [acpRoutingEnabled, setAcpRoutingEnabled] = useState(false);
  const [decisionSuggestOnly, setDecisionSuggestOnly] = useState(false);
  const [acpAutoEffortEnabled, setAcpAutoEffortEnabled] = useState(false);
  const [decisionVendor, setDecisionVendor] = useState<DecisionVendor>('typesafe');
  const [decisionApiKey, setDecisionApiKey] = useState('');
  const [configuredVendorKeys, setConfiguredVendorKeys] = useState<Record<DecisionVendor, boolean>>(
    {
      typesafe: false,
      subq: false,
    }
  );
  const [toolPairCompactionEnabled, setToolPairCompactionEnabled] = useState(false);
  const [numbers, setNumbers] = useState(defaultNumberSettings);

  useEffect(() => {
    let active = true;

    Promise.all([
      read('GOOSE_MAX_TURNS', false),
      read('GOOSE_AUTO_COMPACT_THRESHOLD', false),
      read('GOOSE_AUTO_COMPACT_TOKEN_LIMIT', false),
      read('GOOSE_SLASH_COMMANDS_ENABLED', false),
      read('GOOSE_TOOL_PAIR_SUMMARIZATION', false),
      read('GOOSE_TOOL_CALL_CUTOFF', false),
      read('GOOSE_RECIPE_RETRY_TIMEOUT_SECONDS', false),
      read('GOOSE_RECIPE_ON_FAILURE_TIMEOUT_SECONDS', false),
      read('GOOSE_STOP_HOOK_BLOCK_CAP', false),
      read('GOOSE_AUTO_EFFORT_ENABLED', false),
      read('TYPESAFE_API_KEY', true),
      read('SUBQ_API_KEY', true),
      read('GOOSE_MODEL_ROUTING_ENABLED', false),
      read('GOOSE_DECISION_PROVIDER', false),
      read('GOOSE_MODEL_ROUTING_ACP', false),
      read('GOOSE_AUTO_EFFORT_ACP', false),
      read('GOOSE_DECISION_SUGGEST_ONLY', false),
    ]).then(
      ([
        maxTurns,
        compactionThreshold,
        compactionTokenLimit,
        slashCommands,
        toolPairCompaction,
        toolCallCutoff,
        retryTimeout,
        failureTimeout,
        stopHookBlockCap,
        autoEffort,
        typesafeApiKey,
        subqApiKey,
        modelRouting,
        vendor,
        acpRouting,
        acpAutoEffort,
        suggestOnly,
      ]) => {
        if (!active) return;

        setSlashCommandsEnabled(typeof slashCommands === 'boolean' ? slashCommands : true);
        setAutoEffortEnabled(typeof autoEffort === 'boolean' ? autoEffort : false);
        setModelRoutingEnabled(modelRouting === true);
        setAcpRoutingEnabled(acpRouting === true);
        setDecisionSuggestOnly(suggestOnly === true);
        setAcpAutoEffortEnabled(acpAutoEffort === true);
        setDecisionVendor(vendor === 'subq' ? 'subq' : 'typesafe');
        setConfiguredVendorKeys({
          typesafe: hasConfiguredSecret(typesafeApiKey),
          subq: hasConfiguredSecret(subqApiKey),
        });
        setToolPairCompactionEnabled(
          typeof toolPairCompaction === 'boolean' ? toolPairCompaction : false
        );
        setNumbers({
          maxTurns: String(readNumber(maxTurns, 1000)),
          compactionThreshold: String(
            Number((readNumber(compactionThreshold, 0.8) * 100).toFixed(2))
          ),
          compactionTokenLimit: String(readNumber(compactionTokenLimit, 225000)),
          toolCallCutoff:
            typeof toolCallCutoff === 'number' && Number.isFinite(toolCallCutoff)
              ? String(toolCallCutoff)
              : '',
          retryTimeout: String(readNumber(retryTimeout, 300)),
          failureTimeout: String(readNumber(failureTimeout, 600)),
          stopHookBlockCap: String(readNumber(stopHookBlockCap, 8)),
        });
      }
    );

    return () => {
      active = false;
    };
  }, [read]);

  const setNumber = (setting: NumberSetting, value: string) => {
    setNumbers((current) => ({ ...current, [setting]: value }));
  };

  const saveNumber = async (
    setting: NumberSetting,
    configKey: string,
    min: number,
    max: number,
    serialize: (value: number) => number = (value) => value,
    integer = true
  ) => {
    const parsed = Number(numbers[setting]);
    const clamped = Math.min(max, Math.max(min, Number.isFinite(parsed) ? parsed : min));
    const value = integer ? Math.round(clamped) : clamped;
    setNumber(setting, String(value));
    await upsert(configKey, serialize(value), false);
  };

  const handleToolPairCompactionToggle = async (checked: boolean) => {
    setToolPairCompactionEnabled(checked);
    await upsert('GOOSE_TOOL_PAIR_SUMMARIZATION', checked, false);
  };

  const handleSlashCommandsToggle = async (checked: boolean) => {
    setSlashCommandsEnabled(checked);
    await upsert('GOOSE_SLASH_COMMANDS_ENABLED', checked, false);
  };

  const handleAutoEffortToggle = async (checked: boolean) => {
    setAutoEffortEnabled(checked);
    await upsert('GOOSE_AUTO_EFFORT_ENABLED', checked, false);
  };

  const handleAcpAutoEffortToggle = async (checked: boolean) => {
    setAcpAutoEffortEnabled(checked);
    await upsert('GOOSE_AUTO_EFFORT_ACP', checked, false);
  };

  const handleModelRoutingToggle = async (checked: boolean) => {
    setModelRoutingEnabled(checked);
    await upsert('GOOSE_MODEL_ROUTING_ENABLED', checked, false);
  };

  const handleAcpRoutingToggle = async (checked: boolean) => {
    setAcpRoutingEnabled(checked);
    await upsert('GOOSE_MODEL_ROUTING_ACP', checked, false);
  };

  const handleDecisionSuggestOnlyToggle = async (checked: boolean) => {
    setDecisionSuggestOnly(checked);
    await upsert('GOOSE_DECISION_SUGGEST_ONLY', checked, false);
  };

  const handleDecisionVendorChange = async (vendor: DecisionVendor) => {
    setDecisionVendor(vendor);
    setDecisionApiKey('');
    await upsert('GOOSE_DECISION_PROVIDER', vendor, false);
  };

  const saveDecisionApiKey = async () => {
    const apiKey = decisionApiKey.trim();
    if (!apiKey) return;
    await upsert(decisionVendorSecretKey[decisionVendor], apiKey, true);
    setDecisionApiKey('');
    setConfiguredVendorKeys((current) => ({ ...current, [decisionVendor]: true }));
  };

  const removeDecisionApiKey = async () => {
    await remove(decisionVendorSecretKey[decisionVendor], true);
    setDecisionApiKey('');
    setConfiguredVendorKeys((current) => ({ ...current, [decisionVendor]: false }));
  };

  const decisionModelInUse = autoEffortEnabled || modelRoutingEnabled;
  const decisionApiKeyConfigured = configuredVendorKeys[decisionVendor];

  const saveToolCallCutoff = async () => {
    if (numbers.toolCallCutoff.trim() === '') {
      await remove('GOOSE_TOOL_CALL_CUTOFF', false);
      return;
    }
    await saveNumber('toolCallCutoff', 'GOOSE_TOOL_CALL_CUTOFF', 1, 100000);
  };

  return (
    <section className="pr-4">
      <Card className="rounded-xl">
        <CardHeader>
          <CardTitle>{intl.formatMessage(i18n.title)}</CardTitle>
        </CardHeader>

        <CardContent className="px-4">
          <h3 className="mb-1 text-xs font-semibold uppercase tracking-wider text-text-secondary">
            {intl.formatMessage(i18n.operationsHeading)}
          </h3>

          <OperationRow
            title={intl.formatMessage(i18n.slashCommandsTitle)}
            description={intl.formatMessage(i18n.slashCommandsDescription)}
            enabled={slashCommandsEnabled}
            onEnabledChange={handleSlashCommandsToggle}
          />

          <OperationRow
            title={intl.formatMessage(i18n.autoEffortTitle)}
            description={intl.formatMessage(i18n.autoEffortDescription)}
            enabled={autoEffortEnabled}
            onEnabledChange={handleAutoEffortToggle}
          >
            <AcpOptIn
              label={intl.formatMessage(i18n.autoEffortAcpLabel)}
              checked={acpAutoEffortEnabled}
              disabled={!autoEffortEnabled}
              coveredNote={
                decisionSuggestOnly ? intl.formatMessage(i18n.acpCoveredBySuggestOnly) : null
              }
              onChange={handleAcpAutoEffortToggle}
            />
          </OperationRow>

          <OperationRow
            title={intl.formatMessage(i18n.modelRoutingTitle)}
            description={intl.formatMessage(i18n.modelRoutingDescription)}
            enabled={modelRoutingEnabled}
            onEnabledChange={handleModelRoutingToggle}
          >
            <AcpOptIn
              label={intl.formatMessage(i18n.modelRoutingAcpLabel)}
              checked={acpRoutingEnabled}
              disabled={!modelRoutingEnabled}
              coveredNote={
                decisionSuggestOnly ? intl.formatMessage(i18n.acpCoveredBySuggestOnly) : null
              }
              onChange={handleAcpRoutingToggle}
            />
          </OperationRow>

          <OperationRow
            title={intl.formatMessage(i18n.decisionModelTitle)}
            description={intl.formatMessage(i18n.decisionModelDescription)}
          >
            <div className="flex w-full max-w-xl flex-col gap-2">
              <label className="flex items-center gap-2 text-xs text-text-secondary">
                <span>{intl.formatMessage(i18n.decisionVendorLabel)}</span>
                <select
                  value={decisionVendor}
                  disabled={!decisionModelInUse}
                  onChange={(event) =>
                    handleDecisionVendorChange(event.target.value as DecisionVendor)
                  }
                  className="rounded border border-border-primary bg-background-primary px-2 py-1 text-sm text-text-primary"
                >
                  <option value="typesafe">
                    {intl.formatMessage(i18n.decisionVendorTypesafe)}
                  </option>
                  <option value="subq">{intl.formatMessage(i18n.decisionVendorSubq)}</option>
                </select>
              </label>
              <label className="text-xs text-text-secondary">
                {intl.formatMessage(
                  decisionVendor === 'subq' ? i18n.subqApiKeyLabel : i18n.typesafeApiKeyLabel
                )}
                {decisionApiKeyConfigured && (
                  <span className="ml-2 text-green-600">
                    {intl.formatMessage(i18n.apiKeyConfigured)}
                  </span>
                )}
              </label>
              <div className="flex flex-wrap items-center gap-2">
                <Input
                  type="password"
                  value={decisionApiKey}
                  disabled={!decisionModelInUse}
                  placeholder={intl.formatMessage(i18n.typesafeApiKeyPlaceholder)}
                  onChange={(event) => setDecisionApiKey(event.target.value)}
                />
                <Button
                  size="sm"
                  disabled={!decisionModelInUse || !decisionApiKey.trim()}
                  onClick={saveDecisionApiKey}
                >
                  {intl.formatMessage(i18n.saveApiKey)}
                </Button>
                {decisionApiKeyConfigured && (
                  <Button
                    variant="outline"
                    size="sm"
                    disabled={!decisionModelInUse}
                    onClick={removeDecisionApiKey}
                  >
                    {intl.formatMessage(i18n.removeApiKey)}
                  </Button>
                )}
              </div>
              <label className="flex items-center gap-2 text-xs text-text-secondary">
                <input
                  type="checkbox"
                  checked={decisionSuggestOnly}
                  disabled={!decisionModelInUse}
                  onChange={(event) => handleDecisionSuggestOnlyToggle(event.target.checked)}
                  className="h-4 w-4 cursor-pointer rounded border-border-primary accent-bgApp"
                />
                <span>{intl.formatMessage(i18n.decisionSuggestOnlyLabel)}</span>
              </label>
            </div>
          </OperationRow>

          <OperationRow
            title={intl.formatMessage(i18n.maxTurnsTitle)}
            description={intl.formatMessage(i18n.maxTurnsDescription)}
          >
            <NumberInput
              label={intl.formatMessage(i18n.turnsLabel)}
              value={numbers.maxTurns}
              min={1}
              max={10000}
              onChange={(value) => setNumber('maxTurns', value)}
              onBlur={() => saveNumber('maxTurns', 'GOOSE_MAX_TURNS', 1, 10000)}
            />
          </OperationRow>

          <OperationRow
            title={intl.formatMessage(i18n.contextCompactionTitle)}
            description={intl.formatMessage(i18n.contextCompactionDescription)}
          >
            <div className="flex flex-wrap items-center gap-4">
              <NumberInput
                label={intl.formatMessage(i18n.thresholdLabel)}
                value={numbers.compactionThreshold}
                min={1}
                max={99}
                step={0.1}
                onChange={(value) => setNumber('compactionThreshold', value)}
                onBlur={() =>
                  saveNumber(
                    'compactionThreshold',
                    'GOOSE_AUTO_COMPACT_THRESHOLD',
                    1,
                    99,
                    (value) => value / 100,
                    false
                  )
                }
              />
              <NumberInput
                label={intl.formatMessage(i18n.tokenLimitLabel)}
                value={numbers.compactionTokenLimit}
                min={1000}
                max={10000000}
                step={1000}
                onChange={(value) => setNumber('compactionTokenLimit', value)}
                onBlur={() =>
                  saveNumber(
                    'compactionTokenLimit',
                    'GOOSE_AUTO_COMPACT_TOKEN_LIMIT',
                    1000,
                    10000000
                  )
                }
              />
            </div>
          </OperationRow>

          <OperationRow
            title={intl.formatMessage(i18n.toolPairCompactionTitle)}
            description={intl.formatMessage(i18n.toolPairCompactionDescription)}
            enabled={toolPairCompactionEnabled}
            onEnabledChange={handleToolPairCompactionToggle}
          >
            <div className="flex flex-wrap items-center gap-4">
              <NumberInput
                label={intl.formatMessage(i18n.cutoffLabel)}
                value={numbers.toolCallCutoff}
                min={1}
                max={100000}
                placeholder={intl.formatMessage(i18n.autoPlaceholder)}
                disabled={!toolPairCompactionEnabled}
                onChange={(value) => setNumber('toolCallCutoff', value)}
                onBlur={saveToolCallCutoff}
              />
            </div>
          </OperationRow>

          <OperationRow
            title={intl.formatMessage(i18n.recipeRetryTitle)}
            description={intl.formatMessage(i18n.recipeRetryDescription)}
          >
            <div className="flex flex-col gap-2">
              <NumberInput
                label={intl.formatMessage(i18n.retryTimeoutLabel)}
                value={numbers.retryTimeout}
                min={1}
                max={3600}
                onChange={(value) => setNumber('retryTimeout', value)}
                onBlur={() =>
                  saveNumber('retryTimeout', 'GOOSE_RECIPE_RETRY_TIMEOUT_SECONDS', 1, 3600)
                }
              />
              <NumberInput
                label={intl.formatMessage(i18n.failureTimeoutLabel)}
                value={numbers.failureTimeout}
                min={1}
                max={3600}
                onChange={(value) => setNumber('failureTimeout', value)}
                onBlur={() =>
                  saveNumber('failureTimeout', 'GOOSE_RECIPE_ON_FAILURE_TIMEOUT_SECONDS', 1, 3600)
                }
              />
            </div>
          </OperationRow>

          <OperationRow
            title={intl.formatMessage(i18n.stopHooksTitle)}
            description={intl.formatMessage(i18n.stopHooksDescription)}
          >
            <NumberInput
              label={intl.formatMessage(i18n.blockLimitLabel)}
              value={numbers.stopHookBlockCap}
              min={1}
              max={100}
              onChange={(value) => setNumber('stopHookBlockCap', value)}
              onBlur={() => saveNumber('stopHookBlockCap', 'GOOSE_STOP_HOOK_BLOCK_CAP', 1, 100)}
            />
          </OperationRow>
        </CardContent>
      </Card>
    </section>
  );
}
