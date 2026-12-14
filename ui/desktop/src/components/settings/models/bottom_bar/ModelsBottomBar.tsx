import { Sliders, Bot, LoaderCircle, Settings, History, Check, Cloud } from 'lucide-react';
import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useModelAndProvider } from '../../../ModelAndProviderContext';
import { SwitchModelModal } from '../subcomponents/SwitchModelModal';
import { VertexBackendModal } from '../subcomponents/VertexBackendModal';
import { View } from '../../../../utils/navigationUtils';
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '../../../ui/dropdown-menu';
import { getProviderMetadata, fetchModelReasoning } from '../modelInterface';
import type Model from '../modelInterface';
import { getModelDisplayName } from '../predefinedModelsUtils';
import { acpReadThinkingEffort } from '../../../../acp/providers';
import type { SessionThinkingEffort } from '../../../../acp/thinkingEffort';
import {
  acpReadDefaultLlmBackend,
  acpReadLlmBackend,
  acpSetLlmBackend,
  backendLabel,
  needsGoogleCloudSignIn,
  UNSUPPORTED_LLM_BACKEND,
  type LlmBackendStatus,
} from '../../../../acp/llmBackend';

import { ModelSettingsPanel } from '../../localInference/ModelSettingsPanel';
import { ScrollArea } from '../../../ui/scroll-area';
import { defineMessages, useIntl } from '../../../../i18n';
import type { Message } from '../../../../types/message';
import type { RecentModel } from '../../../../utils/settings';
import { addToRecentModels } from '../../../../utils/recentModels';
import { trackModelChanged } from '../../../../utils/analytics';
import type { LatestDecisions } from '../../../../utils/routedModel';
import { toastError, toastSuccess } from '../../../../toasts';

const i18n = defineMessages({
  selectModel: {
    id: 'modelsBottomBar.selectModel',
    defaultMessage: 'Select Model',
  },
  currentModel: {
    id: 'modelsBottomBar.currentModel',
    defaultMessage: 'Current model',
  },
  loadingModel: {
    id: 'modelsBottomBar.loadingModel',
    defaultMessage: 'Loading model...',
  },
  routedTag: {
    id: 'modelsBottomBar.routedTag',
    defaultMessage: 'routed',
  },
  routedTitle: {
    id: 'modelsBottomBar.routedTitle',
    defaultMessage: 'Model routing picked {routed} for the last reply. The chat model is {model}.',
  },
  suggestedTag: {
    id: 'modelsBottomBar.suggestedTag',
    defaultMessage: 'router: {suggested}',
  },
  suggestedTitle: {
    id: 'modelsBottomBar.suggestedTitle',
    defaultMessage:
      'The decision model would have picked {suggested} for the last reply. It only suggests, so the reply ran on {model}.',
  },
  thinkingEffortTitle: {
    id: 'modelsBottomBar.thinkingEffortTitle',
    defaultMessage: 'Thinking effort: {effort}',
  },
  changeModel: {
    id: 'modelsBottomBar.changeModel',
    defaultMessage: 'Change Model',
  },
  localModelSettings: {
    id: 'modelsBottomBar.localModelSettings',
    defaultMessage: 'Local Model Settings',
  },
  localModelSettingsTitle: {
    id: 'modelsBottomBar.localModelSettingsTitle',
    defaultMessage: 'Local Model Settings — {modelName}',
  },
  resolvedModel: {
    id: 'modelsBottomBar.resolvedModel',
    defaultMessage: 'Resolved model',
  },
  recentModels: {
    id: 'modelsBottomBar.recentModels',
    defaultMessage: 'Recent',
  },
  backend: {
    id: 'modelsBottomBar.backend',
    defaultMessage: 'Backend',
  },
  backendSignIn: {
    id: 'modelsBottomBar.backendSignIn',
    defaultMessage: 'sign in',
  },
  backendSwitchFailed: {
    id: 'modelsBottomBar.backendSwitchFailed',
    defaultMessage: 'Could not switch backend: {reason}',
  },
  configureVertex: {
    id: 'modelsBottomBar.configureVertex',
    defaultMessage: 'Vertex AI settings',
  },
  backendSaved: {
    id: 'modelsBottomBar.backendSaved',
    defaultMessage: 'Saved',
  },
  backendNextSession: {
    id: 'modelsBottomBar.backendNextSession',
    defaultMessage:
      'This backend is applied when the agent starts, so it takes effect in a new chat.',
  },
  backendPending: {
    id: 'modelsBottomBar.backendPending',
    defaultMessage: 'next chat',
  },
  backendNewChat: {
    id: 'modelsBottomBar.backendNewChat',
    defaultMessage:
      'A new chat starts here. Switching the backend inside a chat also changes it for new chats.',
  },
  backendStale: {
    id: 'modelsBottomBar.backendStale',
    defaultMessage:
      'This chat is still on {active}, because it started before {selected} was chosen. Open a new chat to use {selected}.',
  },
});

interface ModelsBottomBarProps {
  sessionId: string | null;
  dropdownRef: React.RefObject<HTMLDivElement>;
  setView: (view: View) => void;
  sessionModel?: string | null;
  sessionProvider?: string | null;
  latestInference?: Message['metadata']['inference'] | null;
  /** What goose's decision model decided for the latest reply, if anything. */
  decisions?: LatestDecisions | null;
  onModelChanged: (override: { model: string; provider: string }) => void;
  /** Keeps a pick for a chat that does not exist yet, instead of saving it as the default. */
  onNextChatModelChange?: (model: Model) => void;
  sessionLoaded?: boolean;
  thinkingEffort?: SessionThinkingEffort | null;
  disabled: boolean;
}

type ModelMenuModal = 'switch-model' | 'local-model-settings' | 'vertex-backend';

export default function ModelsBottomBar({
  sessionId,
  dropdownRef,
  setView,
  sessionModel,
  sessionProvider,
  latestInference,
  decisions,
  onModelChanged,
  onNextChatModelChange,
  sessionLoaded,
  thinkingEffort,
  disabled,
}: ModelsBottomBarProps) {
  // ChatInput owns the override state and passes effective model/provider as sessionModel/sessionProvider.
  // Fall back to config defaults when no session-specific model is available.
  const {
    currentModel: configModel,
    currentProvider: configProvider,
    changeModel,
  } = useModelAndProvider();
  const currentModel = sessionModel ?? configModel;
  const currentProvider = sessionProvider ?? configProvider;

  const intl = useIntl();
  const [displayProvider, setDisplayProvider] = useState<string | null>(null);
  const [displayModelName, setDisplayModelName] = useState<string>(
    intl.formatMessage(i18n.selectModel)
  );
  const [isModelMenuOpen, setIsModelMenuOpen] = useState(false);
  const pendingModalRef = useRef<ModelMenuModal | null>(null);
  const [isAddModelModalOpen, setIsAddModelModalOpen] = useState(false);
  const [isLocalModelSettingsOpen, setIsLocalModelSettingsOpen] = useState(false);
  const [providerDefaultModel, setProviderDefaultModel] = useState<string | null>(null);
  const [recentModels, setRecentModels] = useState<RecentModel[]>([]);
  const [llmBackend, setLlmBackend] = useState<LlmBackendStatus>(UNSUPPORTED_LLM_BACKEND);
  const [switchingBackend, setSwitchingBackend] = useState<string | null>(null);
  const [isVertexBackendOpen, setIsVertexBackendOpen] = useState(false);

  const loadRecentModels = useCallback(async () => {
    const stored = (await window.electron.getSetting('recentModels')) ?? [];
    setRecentModels(stored);
  }, []);

  useEffect(() => {
    void loadRecentModels();
  }, [loadRecentModels]);

  // Show a visible loading placeholder while session metadata is still being fetched,
  // rather than flashing the config default or leaving the footer blank.
  const isModelLoading = Boolean(sessionId && !sessionLoaded);
  const displayModel = currentModel || providerDefaultModel || displayModelName;
  const resolvedModel = latestInference?.resolvedModel ?? null;
  const shouldShowResolvedModel = Boolean(
    !isModelLoading &&
    resolvedModel &&
    latestInference?.provider === currentProvider &&
    latestInference?.requestedModel === currentModel &&
    resolvedModel !== currentModel
  );
  // The chat model is only the fallback while routing picks each reply's model, so
  // name the model that actually answered.
  const decisionsHere =
    !isModelLoading && decisions && latestInference?.provider === currentProvider
      ? decisions
      : null;
  const decidedModel = decisionsHere?.model;
  const routedLabel =
    decidedModel?.applied && decidedModel.name !== currentModel
      ? getModelDisplayName(decidedModel.name)
      : null;
  const suggestedLabel =
    [
      decidedModel && !decidedModel.applied ? getModelDisplayName(decidedModel.name) : null,
      decisionsHere?.suggestedEffort,
    ]
      .filter(Boolean)
      .join(', ') || null;
  const loadingModelLabel = intl.formatMessage(i18n.loadingModel);
  const triggerLabel = isModelLoading ? loadingModelLabel : (routedLabel ?? displayModel);
  const triggerProvider =
    currentProvider && (currentModel || providerDefaultModel) ? currentProvider : null;
  // A session that offers no effort knob reports `off`; showing that is noise, not information.
  const effortLabel =
    !isModelLoading && thinkingEffort && thinkingEffort.value !== 'off'
      ? thinkingEffort.label
      : null;
  const baseTitle = triggerProvider ? `${triggerProvider}/${triggerLabel}` : triggerLabel;
  const effortTitle = effortLabel ? `${baseTitle} · ${effortLabel}` : baseTitle;
  const triggerTitle = routedLabel
    ? intl.formatMessage(i18n.routedTitle, { routed: routedLabel, model: displayModel })
    : effortTitle;
  const menuModelLabel = isModelLoading ? loadingModelLabel : displayModelName;

  useEffect(() => {
    if (!currentProvider) return;
    getProviderMetadata(currentProvider)
      .then((metadata) => {
        setDisplayProvider(metadata.display_name || currentProvider);
      })
      .catch(() => {
        setDisplayProvider(currentProvider);
      });
  }, [currentProvider, currentModel]);

  // Fetch provider default model when provider changes and no current model
  useEffect(() => {
    if (currentProvider && !currentModel) {
      (async () => {
        try {
          const metadata = await getProviderMetadata(currentProvider);
          setProviderDefaultModel(metadata.default_model);
        } catch (error) {
          console.error('Failed to get provider default model:', error);
          setProviderDefaultModel(null);
        }
      })();
    } else if (currentModel) {
      setProviderDefaultModel(null);
    }
  }, [currentProvider, currentModel]);

  useEffect(() => {
    if (!currentModel) return;
    setDisplayModelName(getModelDisplayName(currentModel));
  }, [currentModel]);

  const resolvedDisplayModelName = useMemo(
    () => (resolvedModel ? getModelDisplayName(resolvedModel) : null),
    [resolvedModel]
  );

  const handleModelSelected = (model: string, provider: string) => {
    void loadRecentModels();
    onModelChanged({ model, provider });
  };

  const openModalAfterMenuCloses = (modal: ModelMenuModal) => {
    pendingModalRef.current = modal;
    setIsModelMenuOpen(false);
  };

  const handleModelMenuCloseAutoFocus = (event: Event) => {
    const pendingModal = pendingModalRef.current;
    if (!pendingModal) return;

    pendingModalRef.current = null;
    if (pendingModal === 'switch-model') {
      event.preventDefault();
      setIsAddModelModalOpen(true);
    } else if (pendingModal === 'vertex-backend') {
      event.preventDefault();
      setIsVertexBackendOpen(true);
    } else {
      setIsLocalModelSettingsOpen(true);
    }
  };

  const handleRecentModelClick = async (recent: RecentModel) => {
    const previousModel = currentModel;
    const previousProvider = currentProvider;

    const [reasoning, savedEffort] = await Promise.all([
      fetchModelReasoning(recent.provider, recent.model),
      acpReadThinkingEffort().catch(() => null),
    ]);
    const modelArg = reasoning
      ? {
          name: recent.model,
          provider: recent.provider,
          request_params: { thinking_effort: savedEffort ?? 'off' },
        }
      : { name: recent.model, provider: recent.provider };
    let success = true;
    if (onNextChatModelChange) {
      onNextChatModelChange(modelArg);
    } else {
      success = await changeModel(sessionId, modelArg);
    }
    if (success) {
      trackModelChanged(recent.provider, recent.model);
      if (previousModel && previousProvider) {
        const updated = addToRecentModels(recentModels, previousProvider, previousModel);
        await window.electron.setSetting('recentModels', updated);
        setRecentModels(updated);
      }
      onModelChanged({ model: recent.model, provider: recent.provider });
    }
  };

  // Only read while the menu is open: the Vertex branch checks Google Cloud
  // credentials, which is a network round trip. With no chat yet (the home
  // screen), report the saved default, which is what the next chat starts on.
  useEffect(() => {
    if (!isModelMenuOpen) return;
    const read = sessionId
      ? acpReadLlmBackend(sessionId)
      : currentProvider
        ? acpReadDefaultLlmBackend(currentProvider)
        : null;
    if (!read) return;
    let cancelled = false;
    read
      .then((status) => {
        if (!cancelled) setLlmBackend(status);
      })
      .catch(() => {
        if (!cancelled) setLlmBackend(UNSUPPORTED_LLM_BACKEND);
      });
    return () => {
      cancelled = true;
    };
  }, [isModelMenuOpen, sessionId, currentProvider]);

  const handleBackendSelected = async (backendId: string) => {
    // Only a click that changes nothing at all is a no-op. Picking the backend
    // this chat already runs on is still worth sending when it is not the saved
    // one, otherwise the saved choice can never be moved back.
    if (!sessionId || (backendId === llmBackend.active && backendId === llmBackend.selected)) {
      return;
    }

    setSwitchingBackend(backendId);
    try {
      const status = await acpSetLlmBackend(sessionId, backendId, {
        signIn: needsGoogleCloudSignIn(llmBackend, backendId),
        currentModel,
      });
      setLlmBackend(status);

      // A backend carried by the agent's environment cannot reach the running
      // session. Saying so is not a failure, so it must not arrive as one.
      if (status.appliesNextSession) {
        toastSuccess({
          title: intl.formatMessage(i18n.backendSaved),
          msg: intl.formatMessage(i18n.backendNextSession),
        });
        return;
      }

      // Backends spell model ids differently, so restore the one this backend
      // was last used with rather than carrying the current one across.
      const model = status.options.find((option) => option.id === status.active)?.model;
      if (model && model !== currentModel && currentProvider) {
        const success = await changeModel(sessionId, { name: model, provider: currentProvider });
        if (success) onModelChanged({ model, provider: currentProvider });
      }
    } catch (error) {
      toastError({
        title: intl.formatMessage(i18n.backend),
        msg: intl.formatMessage(i18n.backendSwitchFailed, {
          reason: error instanceof Error ? error.message : String(error),
        }),
      });
    } finally {
      setSwitchingBackend(null);
    }
  };

  const vertexRouting = {
    projectId: llmBackend.vertex?.projectId ?? '',
    region: llmBackend.vertex?.region ?? '',
    model: llmBackend.options.find((option) => option.id === 'vertex')?.model ?? '',
  };

  const filteredRecentModels = recentModels.filter(
    (r) => !(r.model === currentModel && r.provider === currentProvider)
  );

  return (
    <div className="relative flex items-center" ref={dropdownRef}>
      <DropdownMenu open={isModelMenuOpen} onOpenChange={setIsModelMenuOpen}>
        <DropdownMenuTrigger
          disabled={disabled}
          className="flex items-center hover:cursor-pointer max-w-[180px] md:max-w-[200px] lg:max-w-[380px] min-w-0 text-text-primary/70 hover:text-text-primary transition-colors disabled:cursor-not-allowed disabled:opacity-50"
        >
          <div className="flex items-center truncate max-w-[130px] md:max-w-[200px] lg:max-w-[360px] min-w-0">
            <Bot className="mr-1 h-4 w-4 flex-shrink-0" />
            {isModelLoading ? (
              <span
                data-testid="model-loading-state"
                className="inline-flex items-center gap-1 truncate text-xs"
              >
                <LoaderCircle className="h-3 w-3 animate-spin flex-shrink-0" />
                <span className="truncate">{triggerLabel}</span>
              </span>
            ) : (
              <span
                className="grid min-w-0 grid-cols-[minmax(0,max-content)_auto_minmax(0,max-content)] text-xs"
                title={triggerTitle}
              >
                {triggerProvider && (
                  <>
                    <bdi dir="auto" className="truncate">
                      {triggerProvider}
                    </bdi>
                    <span>/</span>
                  </>
                )}
                <bdi dir="auto" className="truncate">
                  {triggerLabel}
                </bdi>
              </span>
            )}
            {routedLabel && (
              <span
                data-testid="routed-model-label"
                className="ml-1 flex-shrink-0 text-xs text-text-muted"
                title={triggerTitle}
              >
                · {intl.formatMessage(i18n.routedTag)}
              </span>
            )}
            {suggestedLabel && (
              <span
                data-testid="decision-suggestion-label"
                className="ml-1 flex-shrink-0 text-xs text-text-muted"
                title={intl.formatMessage(i18n.suggestedTitle, {
                  suggested: suggestedLabel,
                  model: [
                    getModelDisplayName(latestInference?.requestedModel ?? displayModel),
                    effortLabel,
                  ]
                    .filter(Boolean)
                    .join(', '),
                })}
              >
                · {intl.formatMessage(i18n.suggestedTag, { suggested: suggestedLabel })}
              </span>
            )}
            {effortLabel && (
              <span
                data-testid="thinking-effort-label"
                className="ml-1 flex-shrink-0 text-xs text-text-muted"
                title={intl.formatMessage(i18n.thinkingEffortTitle, { effort: effortLabel })}
              >
                · {effortLabel}
              </span>
            )}
          </div>
        </DropdownMenuTrigger>
        <DropdownMenuContent
          side="top"
          align="center"
          className="w-96 text-sm"
          onCloseAutoFocus={handleModelMenuCloseAutoFocus}
        >
          <h6 className="text-xs text-text-primary mt-2 ml-2">
            {intl.formatMessage(i18n.currentModel)}
          </h6>
          <p className="flex items-center justify-between text-sm mx-2 pb-2 border-b mb-2">
            {menuModelLabel}
            {!isModelLoading && displayProvider && ` — ${displayProvider}`}
          </p>
          {shouldShowResolvedModel && resolvedDisplayModelName && (
            <div className="mx-2 pb-2 border-b mb-2">
              <h6 className="text-xs text-text-primary">
                {intl.formatMessage(i18n.resolvedModel)}
              </h6>
              <p className="text-xs text-text-primary truncate" title={resolvedModel ?? undefined}>
                {resolvedDisplayModelName}
              </p>
            </div>
          )}
          {filteredRecentModels.length > 0 && (
            <>
              <h6 className="text-xs text-text-primary mt-2 ml-2">
                {intl.formatMessage(i18n.recentModels)}
              </h6>
              {filteredRecentModels.map((recent) => (
                <DropdownMenuItem
                  key={`${recent.provider}/${recent.model}`}
                  onClick={() => void handleRecentModelClick(recent)}
                >
                  <History className="mr-2 h-3.5 w-3.5 flex-shrink-0 text-text-secondary" />
                  <span className="truncate">
                    {getModelDisplayName(recent.model)} — {recent.provider}
                  </span>
                </DropdownMenuItem>
              ))}
              <DropdownMenuSeparator />
            </>
          )}
          {llmBackend.supported && !sessionId && (
            <>
              <h6 className="text-xs text-text-primary mt-2 ml-2">
                {intl.formatMessage(i18n.backend)}
              </h6>
              <div
                data-testid="next-chat-backend"
                className="flex items-center px-2 py-1.5 text-sm"
              >
                <Cloud className="mr-2 h-3.5 w-3.5 flex-shrink-0 text-text-secondary" />
                <span className="truncate" title={backendLabel(llmBackend, llmBackend.active)}>
                  {backendLabel(llmBackend, llmBackend.active)}
                </span>
                <Check className="ml-auto h-3.5 w-3.5" />
              </div>
              <p className="text-xs text-text-muted mx-2 mb-1">
                {intl.formatMessage(i18n.backendNewChat)}
              </p>
              <DropdownMenuSeparator />
            </>
          )}
          {llmBackend.supported && sessionId && (
            <>
              <h6 className="text-xs text-text-primary mt-2 ml-2">
                {intl.formatMessage(i18n.backend)}
              </h6>
              {llmBackend.options.map((option) => (
                <DropdownMenuItem
                  key={option.id}
                  disabled={!option.configured || switchingBackend !== null}
                  onSelect={(event) => {
                    event.preventDefault();
                    void handleBackendSelected(option.id);
                  }}
                >
                  {switchingBackend === option.id ? (
                    <LoaderCircle className="mr-2 h-3.5 w-3.5 flex-shrink-0 animate-spin" />
                  ) : (
                    <Cloud className="mr-2 h-3.5 w-3.5 flex-shrink-0 text-text-secondary" />
                  )}
                  <span className="truncate" title={option.label}>
                    {option.label}
                    {needsGoogleCloudSignIn(llmBackend, option.id) && option.configured
                      ? ` — ${intl.formatMessage(i18n.backendSignIn)}`
                      : ''}
                  </span>
                  {option.id === llmBackend.active && <Check className="ml-auto h-3.5 w-3.5" />}
                  {llmBackend.appliesNextSession && option.id === llmBackend.selected && (
                    <span className="ml-auto text-xs text-text-muted">
                      {intl.formatMessage(i18n.backendPending)}
                    </span>
                  )}
                </DropdownMenuItem>
              ))}
              {llmBackend.appliesNextSession && (
                <p className="text-xs text-text-muted mx-2 mb-1">
                  {intl.formatMessage(i18n.backendStale, {
                    active: backendLabel(llmBackend, llmBackend.active),
                    selected: backendLabel(llmBackend, llmBackend.selected),
                  })}
                </p>
              )}
              {llmBackend.options
                .filter((option) => !option.configured && option.detail)
                .map((option) => (
                  <p key={`${option.id}-detail`} className="text-xs text-text-muted mx-2 mb-1">
                    {option.detail}
                  </p>
                ))}
              <DropdownMenuItem onSelect={() => openModalAfterMenuCloses('vertex-backend')}>
                <span className="text-xs">{intl.formatMessage(i18n.configureVertex)}</span>
                <Settings className="ml-auto h-3.5 w-3.5" />
              </DropdownMenuItem>
              <DropdownMenuSeparator />
            </>
          )}
          <DropdownMenuItem onSelect={() => openModalAfterMenuCloses('switch-model')}>
            <span>{intl.formatMessage(i18n.changeModel)}</span>
            <Sliders className="ml-auto h-4 w-4 rotate-90" />
          </DropdownMenuItem>
          {currentProvider === 'local' && currentModel && (
            <DropdownMenuItem onSelect={() => openModalAfterMenuCloses('local-model-settings')}>
              <span>{intl.formatMessage(i18n.localModelSettings)}</span>
              <Settings className="ml-auto h-4 w-4" />
            </DropdownMenuItem>
          )}
        </DropdownMenuContent>
      </DropdownMenu>

      {isAddModelModalOpen ? (
        <SwitchModelModal
          sessionId={sessionId}
          setView={setView}
          onClose={() => setIsAddModelModalOpen(false)}
          sessionModel={currentModel}
          sessionProvider={currentProvider}
          onModelSelected={(model, provider) => handleModelSelected(model, provider)}
          onNextChatModelChange={onNextChatModelChange}
        />
      ) : null}

      {isVertexBackendOpen && sessionId && (
        <VertexBackendModal
          sessionId={sessionId}
          projectId={vertexRouting.projectId}
          region={vertexRouting.region}
          model={vertexRouting.model}
          onSaved={setLlmBackend}
          onClose={() => setIsVertexBackendOpen(false)}
        />
      )}

      {isLocalModelSettingsOpen && currentModel && (
        <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/50">
          <div className="bg-background-primary border border-border-primary rounded-lg shadow-lg w-[480px] max-h-[80vh] flex flex-col">
            <div className="flex items-center justify-between px-4 py-3 border-b border-border-subtle">
              <h3 className="text-sm font-medium text-text-default">
                {intl.formatMessage(i18n.localModelSettingsTitle, {
                  modelName: getModelDisplayName(currentModel),
                })}
              </h3>
              <button
                onClick={() => setIsLocalModelSettingsOpen(false)}
                className="text-text-muted hover:text-text-default text-lg leading-none"
              >
                ×
              </button>
            </div>
            <ScrollArea className="flex-1 px-4 py-3 overflow-y-auto max-h-[calc(80vh-52px)]">
              <ModelSettingsPanel modelId={currentModel} />
            </ScrollArea>
          </div>
        </div>
      )}
    </div>
  );
}
