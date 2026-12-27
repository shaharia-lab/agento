import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { api } from "../lib/api";
import { describeError, useResource, usePoll } from "../lib/hooks";
import { dateTime, relativeTime } from "../lib/format";
import { DESTROY, SUBMIT_CREATE } from "../lib/formVerbs";
import { SaveBar } from "../components/SaveBar";
import { Icon } from "../lib/icons";
import { openExternal } from "../lib/tauri";
import {
  Checkbox,
  Dropdown,
  Empty,
  InspGroup,
  InspRow,
  Search,
  Segmented,
  Splitter,
  Switch,
} from "../components/ui";
import { DirField, useDirPicker } from "../components/DirField";
import { SlackUserPicker } from "../components/SlackUserPicker";
import {
  MODELS,
  PERMISSION_MODES,
  permissionLabel,
  withCurrent,
} from "../lib/agentOptions";
import type {
  Agent,
  AvailableTool,
  ClaudeSettingsProfile,
  Integration,
  ScheduledTask,
  ServiceConfig,
  TriggerRule,
  SlackUser,
} from "../lib/types";
import {
  connectionState,
  inboundState,
  modeFor,
  NOT_CONNECTED,
  PROVIDERS,
  providerFor,
  unavailableCopy,
  type AuthMode,
  type CredField,
  type InboundCopy,
  type Provider,
  type TriggerSenders,
  type TriggerTargets,
} from "./integrations/catalog";
import "../styles/integrations.css";

/* ============================================================================
   Integrations — connect a provider, then choose what its agents may call.

   **The connect screen and the edit screen render the same form** (#517).
   `ConnectForm` and `IntegrationDetail` were written independently and every
   wrapper around the two shared pieces (`CredentialFields`, `ServiceEditor`)
   drifted: the same Name field sat under two different headings, in two
   different positions, and the one sentence explaining what the checkbox grid
   means was shown only to people who had never used the app before.

   The rule that replaced it, and the three things that keep it true:

   * **`ConnectionFields` and `ServicesSection` are the shared body**, composed
     by both screens. A field cannot appear on one and not the other, and it
     cannot move on one screen alone.
   * **Every heading and help string below is a module constant.** Two screens
     spelling one heading twice is exactly how the drift started, so a rename
     here changes both.
   * **Edit-only sections render *after* the shared body** — Authorisation, the
     inbound connection, the trigger rules and the *Enabled*
     switch. Both screens therefore open on the same thing, and the layout a
     user learns on the way in is the one they meet on the way back.

   **Two providers take inbound messages, each over a connection Agento opens**
   (#569, #676). `supportsTriggers` buys the trigger-rules list on both; the
   transport beside it is the catalog's `inbound` entry — Socket Mode for
   Slack, long polling for Telegram — and `InboundPanel` renders either from
   it. Telegram's webhook panel went with #676: a desktop app has no public
   URL for Telegram to push to.
   ========================================================================== */

/** The heading over Name, the auth method and the credential fields. */
const CONNECTION_TITLE = "Connection";
/** The heading over the service/tool grid. */
const SERVICES_TITLE = "Services and tools";
/** The heading over the edit-only *Enabled* switch. */
const AVAILABILITY_TITLE = "Availability";
/** The heading over the inbound switch and its status (#569, #676). */
const INBOUND_TITLE = "Inbound";

const NAME_HELP =
  "How this connection is labelled in Agento. Useful when you connect the same provider twice.";
const SERVICES_HELP =
  "Only the tools you leave on are exposed to agents. You can change this later.";
const STORED_SECRET_HELP =
  "Agento cannot show a stored secret back to you, and does not need to — leave this alone and saving keeps it.";
/**
 * Why the app token cannot be set on its own.
 *
 * `PUT /api/integrations/{id}` is three-valued and any credentials blob it is
 * sent **replaces** the stored one whole (#515), so there is no way to add one
 * key without restating the rest. Saying so is better than a Save that quietly
 * takes the bot token with it — which is also what the backend assumes, since
 * a replacing blob with no app token clears `inbound_enabled` on the way past.
 */
const REPLACE_BLOB_WARNING =
  "Credentials are stored as one value, so saving replaces every field below — fill in each one you want kept, not only the one you are changing.";
const APP_TOKEN_REPLACE_WARNING =
  "Leaving the app token blank drops the stored one and turns Socket Mode off.";

type Selection =
  | {
      kind: "integration";
      id: string;
      /**
       * A credential rejection the *create* form could not report, because it
       * unmounts as this selection is made. One-shot: the detail pane seeds its
       * own error from it and never reads it again, which is why it lives on
       * the selection rather than beside the row.
       */
      authError?: string;
    }
  | { kind: "provider"; type: string };

type Services = Record<string, ServiceConfig>;

function emptyServices(provider: Provider, on: boolean): Services {
  const out: Services = {};
  for (const s of provider.services) {
    out[s.key] = { enabled: on, tools: on ? s.tools.map((t) => t.name) : [] };
  }
  return out;
}

/**
 * The fields the credential block offers: the selected mode's, plus the one
 * that sits beside every mode (#569 — Slack's `app_token`).
 *
 * One function rather than the spread written at each site, for the reason
 * `hasTypedCredentials` gives: the set that is *rendered*, the set that decides
 * a blob is being sent and the set that is actually built are only correct
 * while all three agree.
 */
function credentialFields(provider: Provider, mode: AuthMode): CredField[] {
  return provider.extraField ? [...mode.fields, provider.extraField] : mode.fields;
}

function buildCredentials(
  provider: Provider,
  mode: AuthMode,
  values: Record<string, string>
): Record<string, string> {
  const out: Record<string, string> = {};
  if (provider.hasAuthModeField) out.auth_mode = mode.value;
  for (const f of credentialFields(provider, mode)) {
    out[f.key] = (values[f.key] ?? "").trim();
  }
  return out;
}

/**
 * The credentials blob for a *save*, or `undefined` when the user typed
 * nothing (#515).
 *
 * `PUT /api/integrations/{id}` is three-valued: an absent `credentials` key
 * leaves the stored blob alone, and any present value — `{}` included —
 * replaces it. So "the user did not touch the credential fields" has to be
 * spelled as *sending no key*, which is what `undefined` becomes when the
 * request object is spread. Building the blob unconditionally is what used to
 * make every save a wipe, and it is why the field had its own quarantined
 * section behind a warning.
 *
 * This is `ProvidersView`'s `...(hasKey ? { api_key } : {})`, one level up:
 * there the credential is one string, here it is a map, so "typed nothing" is
 * "no field of the selected mode has a value".
 */
function credentialsToSave(
  provider: Provider,
  mode: AuthMode,
  values: Record<string, string>
): Record<string, string> | undefined {
  return hasTypedCredentials(provider, mode, values)
    ? buildCredentials(provider, mode, values)
    : undefined;
}

/**
 * Whether the blob about to be sent is a *whole* credential for the selected
 * mode.
 *
 * `provider.extraField` is deliberately absent from this: Slack's app token is
 * optional, and a row with no Socket Mode is a perfectly good integration. The
 * asymmetry with `hasTypedCredentials`, which *does* count it, is the point —
 * typing an app token alone means a blob is being sent, and a sent blob
 * replaces the stored one whole (#515), so the mode's own fields have to come
 * with it or the save would wipe the token it is meant to sit beside.
 */
function credentialsComplete(mode: AuthMode, values: Record<string, string>): boolean {
  return mode.fields.every((f) => (values[f.key] ?? "").trim() !== "");
}

/**
 * Whether the user has supplied a credential at all — the predicate that
 * decides both whether a save *sends* a `credentials` key and whether the form
 * insists the blob be complete before it will.
 *
 * One function rather than the same `.some()` written at both sites: the two
 * are only correct while they agree, and a gate that disagrees with what is
 * actually sent is either a half-filled blob saved as a credential or a save
 * button that never enables. This is the frontend half of the rule
 * `the_two_has_credentials_rules_agree` pins on the backend.
 */
function hasTypedCredentials(
  provider: Provider,
  mode: AuthMode,
  values: Record<string, string>
): boolean {
  return credentialFields(provider, mode).some((f) => (values[f.key] ?? "").trim() !== "");
}

function countTools(services: Services | null | undefined): number {
  if (!services) return 0;
  return Object.values(services).reduce(
    (n, s) => n + (s.enabled ? (s.tools?.length ?? 0) : 0),
    0
  );
}

/**
 * The connection-state badge, wherever it appears (#518).
 *
 * Three badges rendered one boolean and two of them disagreed about the word.
 * A component rather than three calls to `connectionState`, because the class
 * name and the label have to move together: the amber/green pair *is* the
 * state, and a site that took the label and picked its own tone would be the
 * same defect in a different column.
 */
function ConnectionBadge({ authenticated }: { authenticated: boolean }) {
  const state = connectionState(authenticated);
  return <span className={`badge badge--${state.tone}`}>{state.label}</span>;
}

/* ============================================================================
   View
   ========================================================================== */

export function IntegrationsView({ inspectorOpen }: { inspectorOpen: boolean }) {
  const [query, setQuery] = useState("");
  const [selection, setSelection] = useState<Selection>();

  const integrations = useResource(
    (signal) => api.get<Integration[] | null>("/integrations", signal),
    []
  );
  const tools = useResource(
    (signal) => api.get<AvailableTool[] | null>("/integrations/available-tools", signal),
    []
  );

  const list = useMemo(() => integrations.data ?? [], [integrations.data]);

  const reloadAll = useCallback(() => {
    integrations.reload();
    tools.reload();
  }, [integrations, tools]);

  // Land on something as soon as the list arrives, and never leave the
  // selection pointing at an integration that has been removed.
  useEffect(() => {
    if (integrations.loading) return;
    setSelection((current) => {
      if (current?.kind === "integration" && list.some((i) => i.id === current.id)) {
        return current;
      }
      if (current?.kind === "provider") return current;
      if (list.length > 0) return { kind: "integration", id: list[0].id };
      return { kind: "provider", type: PROVIDERS[0].type };
    });
  }, [integrations.loading, list]);

  const needle = query.trim().toLowerCase();
  const connected = list.filter(
    (i) =>
      !needle ||
      i.name.toLowerCase().includes(needle) ||
      i.type.toLowerCase().includes(needle)
  );
  const catalog = PROVIDERS.filter(
    (p) =>
      !needle ||
      p.label.toLowerCase().includes(needle) ||
      p.blurb.toLowerCase().includes(needle)
  );

  const selected =
    selection?.kind === "integration"
      ? list.find((i) => i.id === selection.id)
      : undefined;
  const selectedProvider =
    selection?.kind === "provider"
      ? providerFor(selection.type)
      : selected
        ? providerFor(selected.type)
        : undefined;

  return (
    <div className="panes">
      <div className="pane-list">
        <div className="toolbar">
          <Search value={query} onChange={setQuery} placeholder="Search integrations" />
        </div>
        <div className="list__scroll scroll">
          <div className="listgroup">Connected</div>
          {connected.length === 0 && (
            <div
              style={{
                padding: "var(--sp-4) var(--sp-6)",
                fontSize: "var(--text-sm)",
                color: "var(--fg-tertiary)",
              }}
            >
              {integrations.loading ? "Loading…" : "Nothing connected yet."}
            </div>
          )}
          {connected.map((i) => (
            <IntegrationRow
              key={i.id}
              item={i}
              active={selection?.kind === "integration" && selection.id === i.id}
              onSelect={() => setSelection({ kind: "integration", id: i.id })}
            />
          ))}

          <div className="listgroup">Add integration</div>
          {catalog.map((p) => (
            <ProviderRow
              key={p.type}
              provider={p}
              active={selection?.kind === "provider" && selection.type === p.type}
              onSelect={() => setSelection({ kind: "provider", type: p.type })}
            />
          ))}
        </div>
      </div>

      <Splitter variable="--list-w" min={240} max={460} />

      <div className="pane-detail">
        {integrations.error && !integrations.data ? (
          <Empty
            icon="alert"
            title="Integrations unavailable"
            text={integrations.error}
            action={
              <button className="btn btn--lg" onClick={integrations.reload}>
                <Icon name="refresh" size={14} />
                Try again
              </button>
            }
          />
        ) : selection?.kind === "provider" && selectedProvider ? (
          <ConnectForm
            key={selectedProvider.type}
            provider={selectedProvider}
            onCreated={(id, authError) => {
              reloadAll();
              setSelection({ kind: "integration", id, authError });
            }}
          />
        ) : selected && selectedProvider ? (
          <IntegrationDetail
            key={selected.id}
            item={selected}
            provider={selectedProvider}
            initialError={selection?.kind === "integration" ? selection.authError : undefined}
            onChanged={reloadAll}
            onDeleted={() => {
              setSelection({ kind: "provider", type: selected.type });
              reloadAll();
            }}
          />
        ) : selected ? (
          <Empty icon="plug" {...unavailableCopy(selected.type)} />
        ) : (
          <Empty icon="plug" title="Integrations" text="Choose an integration or a provider." />
        )}
      </div>

      {inspectorOpen && (
        <>
          <Splitter variable="--inspector-w" min={220} max={420} invert />
          <aside className="pane-inspector">
            <div className="inspector__head">Integration</div>
            <div className="inspector__scroll scroll">
              {selected ? (
                <ConnectedInspector
                  item={selected}
                  provider={selectedProvider}
                  tools={tools.data ?? []}
                />
              ) : selectedProvider ? (
                <ProviderInspector provider={selectedProvider} />
              ) : null}
            </div>
          </aside>
        </>
      )}
    </div>
  );
}

/* --- List rows ----------------------------------------------------------- */

function IntegrationRow({
  item,
  active,
  onSelect,
}: {
  item: Integration;
  active: boolean;
  onSelect(): void;
}) {
  const provider = providerFor(item.type);
  return (
    <button className={`listrow ${active ? "listrow--active" : ""}`} onClick={onSelect}>
      <div className={`avatar avatar--${provider?.tone ?? "accent"}`}>
        <Icon name={provider?.icon ?? "plug"} size={15} />
      </div>
      <div className="listrow__body">
        <div className="listrow__top">
          <span className="listrow__title">{item.name}</span>
          {item.authenticated && item.enabled && <span className="dot dot--green" />}
          {item.authenticated && !item.enabled && <span className="dot dot--idle" />}
          {!item.authenticated && <span className="dot dot--amber" />}
        </div>
        <div className="listrow__preview">
          {provider?.label ?? item.type} ·{" "}
          {/* The positive case says something no badge can — how many tools
              this row grants — so this line takes the negative label alone,
              from the constant the badge's own helper returns. It is where the
              two words were most visibly two: it is what a user scans first. */}
          {item.authenticated ? `${countTools(item.services)} tools` : NOT_CONNECTED}
        </div>
      </div>
    </button>
  );
}

function ProviderRow({
  provider,
  active,
  onSelect,
}: {
  provider: Provider;
  active: boolean;
  onSelect(): void;
}) {
  return (
    <button className={`listrow ${active ? "listrow--active" : ""}`} onClick={onSelect}>
      <div className={`avatar avatar--${provider.tone}`}>
        <Icon name={provider.icon} size={15} />
      </div>
      <div className="listrow__body">
        <div className="listrow__top">
          <span className="listrow__title">{provider.label}</span>
        </div>
        <div className="listrow__preview">{provider.blurb}</div>
      </div>
    </button>
  );
}

/* --- Connect a new integration ------------------------------------------- */

function ConnectForm({
  provider,
  onCreated,
}: {
  provider: Provider;
  /**
   * `authError` is the credential check's refusal, when there was one. The row
   * exists either way, so it travels to the detail pane rather than keeping
   * this form mounted — see [`create`].
   */
  onCreated(id: string, authError?: string): void;
}) {
  const [name, setName] = useState(provider.label);
  const [modeValue, setModeValue] = useState(provider.modes[0].value);
  const [values, setValues] = useState<Record<string, string>>({});
  const [services, setServices] = useState<Services>(() => emptyServices(provider, true));
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string>();

  const mode = modeFor(provider, modeValue);
  const ready = name.trim() !== "" && credentialsComplete(mode, values);

  async function create() {
    setBusy(true);
    setError(undefined);
    try {
      const created = await api.post<Integration>("/integrations", {
        name: name.trim(),
        type: provider.type,
        // **Deliberately not offered on this screen** (#517), which is why the
        // *Availability* switch is the one control the edit screen has and this
        // one does not. Connecting a provider is an act of turning it on;
        // a switch here would only ever be used to create something inert, and
        // the edit screen is one click away for the day that changes.
        enabled: true,
        credentials: buildCredentials(provider, mode, values),
        services,
      });
      // Same rule as `IntegrationDetail.save()`: a token credential is only
      // usable once the check has written the `auth` column, so connecting is
      // one action.
      //
      // A refusal is **carried, not swallowed** — the provider's own sentence
      // (`slack API error: invalid_auth`) is the only thing that tells the user
      // what went wrong, and it must not die with this form. The row was
      // created and must not be orphaned, so the error travels to the detail
      // pane instead of keeping the user here.
      if (mode.kind === "token") {
        try {
          await api.post(`/integrations/${created.id}/auth/validate`);
        } catch (err) {
          // The same honesty the save path owes: the user is moved out of this
          // form into a pane for a row they may not realise now exists, so the
          // message has to say that the integration *was* created and is simply
          // not connected.
          onCreated(
            created.id,
            `${describeError(err)} — the integration was created, but the credential was not accepted, so it is not connected.`
          );
          return;
        }
      }
      onCreated(created.id);
    } catch (err) {
      setError(describeError(err));
      setBusy(false);
    }
  }

  /**
   * Throw away everything typed so far without leaving the screen — the
   * connect form's half of the `Discard`/`Revert` pair. There is no stored
   * record to restore, so "back" means the state this form opened in, and
   * `values` is emptied outright because it is the one field that can hold a
   * secret the user pasted by mistake.
   */
  function discard() {
    setName(provider.label);
    setModeValue(provider.modes[0].value);
    setValues({});
    setServices(emptyServices(provider, true));
    setError(undefined);
  }

  return (
    <>
      <div className="toolbar">
        <div className={`avatar avatar--${provider.tone}`} style={{ width: 22, height: 22 }}>
          <Icon name={provider.icon} size={13} />
        </div>
        <div className="toolbar__title">Connect {provider.label}</div>
      </div>

      <div className="scroll" style={{ flex: 1, padding: "var(--sp-8)" }}>
        <div className="form">
          <div className="formsec">
            <div className="formsec__title">About</div>
            <p
              style={{
                fontSize: "var(--text-md)",
                lineHeight: "var(--leading-relaxed)",
                color: "var(--fg-secondary)",
                maxWidth: 560,
              }}
            >
              {provider.blurb}. Once connected, any agent you grant access to can call
              these tools on your behalf.
            </p>
          </div>

          <div className="divider" />

          <ConnectionFields
            provider={provider}
            name={name}
            onName={setName}
            mode={mode}
            modeValue={modeValue}
            onMode={setModeValue}
            values={values}
            onValues={setValues}
            note={
              mode.kind === "oauth" && (
                <div className="msgline">
                  <span className="msgline__icon">
                    <Icon name="info" size={13} />
                  </span>
                  <span>
                    After the integration is created you will be sent to {provider.label} in
                    your browser to authorise it.
                  </span>
                </div>
              )
            }
          />

          <div className="divider" />

          <ServicesSection provider={provider} services={services} onChange={setServices} />

          {error && (
            <div className="msgline msgline--error">
              <span className="msgline__icon">
                <Icon name="alert" size={13} />
              </span>
              <span>{error}</span>
            </div>
          )}

          {/* Always rendered, where the edit screen shows its strip only once
              something changed: nothing here has been stored, so there is no
              state in which the primary action should be absent. */}
          <SaveBar
            creating
            busy={busy}
            canSubmit={ready}
            message={
              ready
                ? // Interpolated rather than spelled out, so the sentence
                  // cannot drift away from the button it names.
                  `Not connected yet — ${provider.label} is added when you press ${SUBMIT_CREATE}.`
                : name.trim() === ""
                  ? "A name is required."
                  : "Fill in every credential field."
            }
            onDiscard={discard}
            onSubmit={create}
          />
        </div>
      </div>
    </>
  );
}

/* --- The shared form body ------------------------------------------------ */

/**
 * Name, the auth method and the credential fields — the block both screens
 * open on (#517).
 *
 * `stored` is the one difference between them, and it is a difference in what
 * exists rather than in layout: only a saved integration can have a secret to
 * keep, so only the edit screen passes it. While it is present the masked line
 * stands in for the auth method and the fields, because the method rides
 * *inside* the credential blob and offering it beside a secret nobody is
 * replacing would let the user change something that sends nothing — see
 * `IntegrationDetail`'s note on `canSave`.
 */
function ConnectionFields({
  provider,
  name,
  onName,
  mode,
  modeValue,
  onMode,
  values,
  onValues,
  stored,
  appTokenStored,
  credentialsStored,
  note,
}: {
  provider: Provider;
  name: string;
  onName(next: string): void;
  mode: AuthMode;
  modeValue: string;
  onMode(next: string): void;
  values: Record<string, string>;
  onValues(next: Record<string, string>): void;
  /**
   * Edit-only, and present only while a stored secret is being kept: renders
   * `••• stored` behind an explicit *Replace* in place of the auth method and
   * the fields (#515).
   */
  stored?: { onReplace(): void };
  /**
   * Edit-only: whether `provider.extraField` currently has a value stored —
   * `has_app_token` for Slack (#569). It is a *second* stored-secret line
   * rather than a second `stored` prop because there is only one blob and only
   * one *Replace*: the extra field rides inside the same credentials object, so
   * a row can hold a bot token and no app token, and the collapsed view has to
   * be able to say so.
   */
  appTokenStored?: boolean;
  /**
   * Edit-only: whether the row holds any credential at all. What it gates is
   * the warning above the inputs — on a row with nothing stored there is
   * nothing a save could replace, which is every connect screen and the one
   * edit case where the fields open by themselves.
   *
   * The warning is also gated on the provider having an `extraField`, which
   * today means Slack alone. #515's replace semantics are every provider's, so
   * the sentence would be true on all six — but a provider whose blob is one
   * mode's fields has nothing a user could *forget* to restate, and #569 is a
   * Slack change. Drop the second gate when a second provider grows a field
   * that sits outside its mode.
   */
  credentialsStored?: boolean;
  /** Anything the screen wants at the foot of the section. */
  note?: ReactNode;
}) {
  /**
   * An OAuth provider that carries no credential fields at all has nothing to
   * mask, so the stored-secret line is gated on this — the block is then Name
   * alone rather than an empty headed section.
   *
   * **The auth-method control is deliberately *not* gated on it.** It is the
   * only way to reach a method that does have fields, so hiding it for a
   * fieldless mode would strand the form on that mode (`modeValue` seeds to
   * `provider.modes[0]`, and nothing else changes it). `CredentialFields`
   * needs no gate at all: it maps over `mode.fields` and renders nothing for
   * an empty one. Unreachable with today's catalogue — every mode of all six
   * providers carries at least one field — and cheap to keep right.
   */
  const needsCredentials = mode.fields.length > 0;
  const extra = provider.extraField;

  return (
    <div className="formsec">
      <div className="formsec__title">{CONNECTION_TITLE}</div>
      <div className="formrow">
        <div className="formrow__label">Name</div>
        <div className="formrow__control">
          <label className="field">
            <input
              value={name}
              onChange={(e) => onName(e.target.value)}
              placeholder={provider.label}
              spellCheck={false}
            />
          </label>
          <div className="formrow__help">{NAME_HELP}</div>
        </div>
      </div>

      {stored ? (
        <>
          {needsCredentials && (
          /* The label stays generic rather than becoming `mode.label`. The
             stored mode *is* reportable since #513, and the inspector reports
             it — but only when the row records one. A multi-mode row saved
             before that field existed records nothing, and `modeValue` falls
             back to `provider.modes[0]` for it, so a Slack row connected by
             OAuth would still be captioned "Bot token" here. As a caption on a
             stored secret that is a claim the app cannot make for every row,
             and this one caption serves all of them. */
          <div className="formrow">
            <div className="formrow__label">Credentials</div>
            <div className="formrow__control">
              <div className="int-storedsecret">
                <span className="mono">••••••••••• stored</span>
                <button className="btn btn--ghost" onClick={stored.onReplace}>
                  Replace
                </button>
              </div>
              <div className="formrow__help">{STORED_SECRET_HELP}</div>
            </div>
          </div>
          )}

          {extra && (
            /* The same treatment as the blob above, on the one key whose
               presence the app reports separately. *Replace* opens the whole
               credential block, because that is the only write there is — see
               `APP_TOKEN_REPLACE_WARNING`. */
            <div className="formrow">
              <div className="formrow__label">{extra.label}</div>
              <div className="formrow__control">
                <div className="int-storedsecret">
                  <span className="mono">
                    {appTokenStored ? "••••••••••• stored" : "Not set"}
                  </span>
                  <button className="btn btn--ghost" onClick={stored.onReplace}>
                    {appTokenStored ? "Replace" : "Add"}
                  </button>
                </div>
                {extra.help && <div className="formrow__help">{extra.help}</div>}
              </div>
            </div>
          )}
        </>
      ) : (
        <>
          {provider.modes.length > 1 && (
            <div className="formrow">
              <div className="formrow__label">Auth method</div>
              <div className="formrow__control">
                <Segmented
                  value={modeValue}
                  options={provider.modes.map((m) => ({ value: m.value, label: m.label }))}
                  onChange={onMode}
                />
              </div>
            </div>
          )}

          {credentialsStored && extra && (
            /* Once, above the fields rather than under one of them: the rule is
               about the blob, not about a key. */
            <div className="msgline msgline--warn">
              <span className="msgline__icon">
                <Icon name="alert" size={13} />
              </span>
              <span>
                {REPLACE_BLOB_WARNING}
                {extra && appTokenStored ? ` ${APP_TOKEN_REPLACE_WARNING}` : ""}
              </span>
            </div>
          )}

          <CredentialFields
            fields={credentialFields(provider, mode)}
            values={values}
            onChange={onValues}
          />
        </>
      )}

      {note}
    </div>
  );
}

/**
 * The service/tool grid under its heading, with the one sentence that explains
 * what the grid means (#517) — which used to render on the connect screen only,
 * so the people who had to live with the choice were the ones never told what
 * it did.
 */
function ServicesSection({
  provider,
  services,
  onChange,
}: {
  provider: Provider;
  services: Services;
  onChange(next: Services): void;
}) {
  return (
    <div className="formsec">
      <div className="formsec__title">{SERVICES_TITLE}</div>
      <div className="formrow__help">{SERVICES_HELP}</div>
      <ServiceEditor provider={provider} services={services} onChange={onChange} />
    </div>
  );
}

/* --- Credentials --------------------------------------------------------- */

function CredentialFields({
  fields,
  values,
  onChange,
}: {
  /** `credentialFields(provider, mode)` — the mode's, plus any extra one. */
  fields: CredField[];
  values: Record<string, string>;
  onChange(next: Record<string, string>): void;
}) {
  return (
    <>
      {fields.map((f) => (
        <div className="formrow" key={f.key}>
          <div className="formrow__label">{f.label}</div>
          <div className="formrow__control">
            <label className="field">
              <input
                type={f.secret ? "password" : "text"}
                value={values[f.key] ?? ""}
                onChange={(e) => onChange({ ...values, [f.key]: e.target.value })}
                placeholder={f.placeholder}
                spellCheck={false}
                autoComplete="off"
              />
            </label>
            {f.help && <div className="formrow__help">{f.help}</div>}
          </div>
        </div>
      ))}
    </>
  );
}

/* --- Services and tools -------------------------------------------------- */

function ServiceEditor({
  provider,
  services,
  onChange,
}: {
  provider: Provider;
  services: Services;
  onChange(next: Services): void;
}) {
  return (
    <div>
      {provider.services.map((info) => {
        const svc = services[info.key] ?? { enabled: false, tools: [] };
        const stored = svc.tools ?? [];
        // What this service actually exposes today, which is not the same as
        // what it stores (#501). Three shapes have to be translated:
        //
        // - **disabled** exposes nothing whatever its list says, so the boxes
        //   read empty — otherwise a row saved as
        //   `{enabled: false, tools: [...]}` shows ticks for tools no agent can
        //   reach, and checking one more silently restores the rest.
        // - **enabled with no list, and no sibling has one either** exposes
        //   *every* tool of the group. Rendering that as nothing ticked is the
        //   exact inverse of the truth, and it is the shape
        //   `POST /api/integrations` and every pre-list row carry — so it is
        //   what a user is most likely to be looking at.
        // - **enabled with no list while a sibling has one** exposes
        //   **nothing**, and this is the case that reads backwards. "Host
        //   everything" is a property of `build_allowed_set`, which unions
        //   *every* enabled service across the whole integration — not of one
        //   group being empty. So a listless `gmail` beside a
        //   `drive: ["list_files"]` matches no name in that union and hosts
        //   zero tools. Ticking it here would not only misreport it: the union
        //   is what makes unchecking one box *grant* the other two.
        // Over the **stored** map, not `provider.services`: `build_allowed_set`
        // unions `services.values()`, so a key outside this app's catalog — one
        // `POST /api/integrations` accepted, since it validates no service
        // names — contributes to the real union while a catalog walk cannot see
        // it. Same answer for every catalog key, since an absent service
        // contributes nothing either way.
        const unionEmpty = Object.values(services).every(
          (other) => !other?.enabled || !other.tools?.length,
        );
        const chosen = !svc.enabled
          ? []
          : stored.length
            ? stored
            : unionEmpty
              ? info.tools.map((t) => t.name)
              : [];
        return (
          <div
            key={info.key}
            className={`svcblock ${svc.enabled ? "" : "svcblock--off"}`}
          >
            <div className="svcblock__head">
              <div className="svcblock__title">
                <span style={{ fontWeight: 500 }}>{info.label}</span>
                <span className="svcblock__desc">{info.description}</span>
              </div>
              <Switch
                on={svc.enabled}
                onChange={(on) =>
                  onChange({
                    ...services,
                    // Turning a service on grants its whole tool set; turning it
                    // off clears the list so nothing lingers server-side.
                    [info.key]: {
                      enabled: on,
                      tools: on ? info.tools.map((t) => t.name) : [],
                    },
                  })
                }
              />
            </div>
            {/* The checkboxes stay mounted when the service is off, and that is
                not cosmetic (#501): unchecking the last tool now turns the
                service off, so hiding them would make the state it lands in a
                dead end — going from "only get_repo" to "only list_repos" would
                mean re-enabling the service, which grants *every* tool. The
                block is already greyed by `svcblock--off`. */}
            <div className="svcblock__tools">
              {info.tools.map((t) => (
                <label className="svctool" key={t.name}>
                  <Checkbox
                    on={chosen.includes(t.name)}
                    onChange={(on) => {
                      const next = on
                        ? [...chosen, t.name]
                        : chosen.filter((x) => x !== t.name);
                      onChange({
                        ...services,
                        // Unchecking the **last** tool turns the service off
                        // rather than storing `{enabled: true, tools: []}`
                        // (#501). The backend reads an empty tool list as
                        // "host everything" — the semantics are ported and
                        // pinned in all six integrations — so that shape means
                        // the exact opposite of what the user just asked for,
                        // and of what the copy above this editor promises.
                        // Checking one is the way back on.
                        [info.key]: {
                          enabled: next.length > 0,
                          tools: next,
                        },
                      });
                    }}
                  />
                  <span className="svctool__body">
                    <span className="svctool__name">{t.name}</span>
                    <span className="svctool__desc">{t.description}</span>
                  </span>
                </label>
              ))}
            </div>
          </div>
        );
      })}
    </div>
  );
}

/* --- Connected integration ----------------------------------------------- */

function IntegrationDetail({
  item,
  provider,
  initialError,
  onChanged,
  onDeleted,
}: {
  item: Integration;
  provider: Provider;
  /** The create form's credential rejection, when this pane opened onto one. */
  initialError?: string;
  onChanged(): void;
  onDeleted(): void;
}) {
  const [name, setName] = useState(item.name);
  const [enabled, setEnabled] = useState(item.enabled);
  const [services, setServices] = useState<Services>(item.services ?? {});
  // Seeded from what the row actually records, so reopening a saved bot-token
  // Slack integration lands on the tab the user picked rather than on the
  // provider's first mode by coincidence.
  const [modeValue, setModeValue] = useState(() => modeFor(provider, item.auth_mode).value);
  const [values, setValues] = useState<Record<string, string>>({});
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState(initialError);
  const [notice, setNotice] = useState<string>();
  const [confirmDelete, setConfirmDelete] = useState(false);

  const mode = modeFor(provider, modeValue);
  /**
   * `find`, deliberately, where everything else here uses `modeFor`.
   *
   * The case it protects is the **multi-mode row that records no mode** — a
   * Slack integration saved before `auth_mode` reached the wire. `modeFor` would
   * resolve that to `bot_token`, and the gate below would then read the OAuth
   * tab as an unsaved switch and disable *Authorise* for a row whose stored mode
   * is genuinely unknown. `undefined` is the honest answer, and it turns the
   * gate off in both tabs, which is the behaviour such a row had before the gate
   * existed. (Single-mode providers cannot reach the gate at all: the Auth
   * method control only renders at `modes.length > 1`, so `mode` never leaves
   * `modes[0]`.)
   */
  const storedMode = provider.modes.find((m) => m.value === item.auth_mode);
  const needsCredentials = mode.fields.length > 0;
  /**
   * Whether the credential inputs are shown at all (#515). A stored secret
   * renders as `••• stored` behind an explicit *Replace*, because Agento
   * cannot show it back and no longer needs to: an untouched field sends no
   * `credentials` key and the stored blob survives.
   *
   * It starts open when there is nothing stored, which is the one case where
   * leaving the field alone keeps the integration unusable.
   */
  const [replacing, setReplacing] = useState(!item.has_credentials);
  const typedCredentials = hasTypedCredentials(provider, mode, values);
  /** The Auth method control is on a method the row does not record. */
  const modeChanged = modeValue !== modeFor(provider, item.auth_mode).value;

  const changed =
    name !== item.name ||
    enabled !== item.enabled ||
    // The Auth method control is an edit like any other. Leaving it out left the
    // savebar unrendered while `AuthSection`'s gate told the user to save —
    // greyed actions, and no Save button anywhere to press.
    modeChanged ||
    JSON.stringify(services) !== JSON.stringify(item.services ?? {}) ||
    typedCredentials;

  // A credential is required only when the user is actually supplying one:
  // a half-filled mode would be saved as a blob with empty values, which is a
  // broken credential rather than a preserved one. Not typing anything is now
  // a complete, valid save — that is the whole point of #515.
  //
  // **A mode switch is the exception, and it is #515 meeting #513.** `auth_mode`
  // rides *inside* `credentials`, and #515 only sends that key when something
  // was typed — so a switch on its own would send nothing, change nothing, and
  // report "Saved.", leaving the control on a method the row does not have.
  // Requiring the credential is also what the switch means: a stored bot token
  // is not an OAuth client pair, so the old blob could not serve the new mode
  // even if it were kept.
  const canSave =
    changed &&
    name.trim() !== "" &&
    (!typedCredentials || credentialsComplete(mode, values)) &&
    (!modeChanged || credentialsComplete(mode, values));

  async function save() {
    setBusy(true);
    setError(undefined);
    setNotice(undefined);
    // A token credential is only usable once it has been checked: the check is
    // what writes the `auth` column, and that column is what `authenticated`
    // — and therefore hosting and `available-tools` — is computed from. So a
    // token save runs it, rather than leaving the integration saved-but-dead
    // behind a second button nobody knows to press.
    const checking = mode.kind === "token" && needsCredentials && credentialsComplete(mode, values);
    try {
      const credentials = credentialsToSave(provider, mode, values);
      await api.put<Integration>(`/integrations/${item.id}`, {
        name: name.trim(),
        type: item.type,
        enabled,
        // Spread, never `credentials: undefined` — `JSON.stringify` drops an
        // undefined value, but spelling it this way is what makes "send no
        // key" the visible intent rather than a serializer side effect.
        ...(credentials ? { credentials } : {}),
        services,
      });
      setValues({});
      // Collapse to `••• stored` only when this save actually stored one.
      // `IntegrationDetail` is keyed on the integration id, so `onChanged()`
      // does not remount it and the `useState` seed below never re-runs — an
      // unconditional `false` would leave a row with nothing stored showing
      // the masked line, claiming a secret that is not there and hiding the
      // one field that would fix it. `item` is still the pre-reload prop,
      // which is exactly right on the path where no credential was sent.
      setReplacing(credentials ? false : !item.has_credentials);
      if (checking) {
        // **After the PUT, never before**: the check reads the credentials the
        // server has stored, not the ones typed above.
        await api.post<{ valid: boolean; validated: boolean }>(
          `/integrations/${item.id}/auth/validate`
        );
      }
      setNotice(checking ? "Saved and checked against the provider." : "Saved.");
    } catch (err) {
      // The PUT may already have committed, so this never claims the save
      // failed — the new credential *is* stored, and saying otherwise would
      // send the user looking for a write that happened.
      //
      // **A failed check now has two outcomes, and the copy has to pick the
      // right one** (#521). A credential the provider *refused* clears the
      // `auth` column and stops the hosted server, so the status is about to
      // read *Not connected* and the old sentence — "any earlier authorisation
      // is what the status above still reflects" — would be a fresh lie. A
      // check that could not reach the provider changes nothing, and there that
      // sentence is exactly right.
      //
      // **The row is what tells them apart, not the error string.** No wire
      // field distinguishes the two (both are the same three-key 400), and
      // matching on the message would be prose coupling that breaks the day a
      // provider rewords its refusal. `authenticated` after the check is the
      // fact itself. A read that fails leaves `stillAuthorised` false, which is
      // the sentence that claims less.
      let stillAuthorised = false;
      if (checking) {
        try {
          stillAuthorised = (await api.get<Integration>(`/integrations/${item.id}`)).authenticated;
        } catch {
          // Nothing to add — the honest-either-way sentence is below.
        }
      }
      setError(
        !checking
          ? describeError(err)
          : stillAuthorised
            ? `${describeError(err)} — the new credential was saved but not accepted, so any earlier authorisation is what the status above still reflects.`
            : `${describeError(err)} — the new credential was saved but the provider refused it, so this integration is not connected and its tools are not being served.`
      );
    } finally {
      // Unconditional, and outside the `try`: the row changed even when the
      // check refused it, so what the pane shows has to be re-read either way.
      onChanged();
      setBusy(false);
    }
  }

  async function remove() {
    setBusy(true);
    setError(undefined);
    try {
      await api.del(`/integrations/${item.id}`);
      onDeleted();
    } catch (err) {
      setError(describeError(err));
      setBusy(false);
    }
  }

  function revert() {
    setName(item.name);
    setEnabled(item.enabled);
    // Required now that the mode is part of `changed`: without it, Revert can
    // never clear the savebar for a switched mode — and it would claim to have
    // restored the stored row while leaving the auth actions disabled.
    setModeValue(modeFor(provider, item.auth_mode).value);
    setServices(item.services ?? {});
    setValues({});
    setReplacing(!item.has_credentials);
    setError(undefined);
    setNotice(undefined);
  }

  return (
    <>
      <div className="toolbar">
        <div className={`avatar avatar--${provider.tone}`} style={{ width: 22, height: 22 }}>
          <Icon name={provider.icon} size={13} />
        </div>
        <div className="toolbar__title">{item.name}</div>
        <ConnectionBadge authenticated={item.authenticated} />
        {!item.enabled && <span className="badge">Disabled</span>}
        <div className="spacer" />
        {confirmDelete ? (
          <span className="confirm">
            {DESTROY} {item.name}? Its stored credentials go with it.
            <button className="btn btn--ghost" onClick={() => setConfirmDelete(false)}>
              Cancel
            </button>
            <button className="btn btn--danger" onClick={remove} disabled={busy}>
              {DESTROY}
            </button>
          </span>
        ) : (
          <button className="btn btn--danger" onClick={() => setConfirmDelete(true)}>
            <Icon name="trash" size={13} />
            {DESTROY}
          </button>
        )}
      </div>

      <div className="scroll" style={{ flex: 1, padding: "var(--sp-8)" }}>
        <div className="form">
          {/* The shared body first, and the edit-only sections after it
              (#517): this screen and the connect screen open on the same
              block, so the layout learned on the way in is the one met on the
              way back. */}
          <ConnectionFields
            provider={provider}
            name={name}
            onName={setName}
            mode={mode}
            modeValue={modeValue}
            onMode={setModeValue}
            values={values}
            onValues={setValues}
            /* The auth method is part of the credential blob, so it is offered
               only alongside the fields that carry it: changing it on its own
               would send nothing and silently do nothing. That is also why
               `canSave` demands a complete credential whenever the mode
               changed — see the note on it. */
            stored={replacing ? undefined : { onReplace: () => setReplacing(true) }}
            appTokenStored={item.has_app_token}
            credentialsStored={item.has_credentials}
          />

          <div className="divider" />

          <ServicesSection provider={provider} services={services} onChange={setServices} />

          <div className="divider" />

          <AuthSection
            item={item}
            mode={mode}
            storedMode={storedMode}
            onChanged={onChanged}
          />

          {provider.supportsTriggers && (
            <>
              {/* Inbound first: a trigger rule only fires once something is
                  delivering messages, so the connection that delivers them is
                  the thing to read before the rules that consume them. */}
              {provider.inbound && (
                <>
                  <div className="divider" />
                  <InboundPanel item={item} copy={provider.inbound} />
                </>
              )}
              <div className="divider" />
              <TriggerRules integrationId={item.id} provider={provider} />
            </>
          )}

          <div className="divider" />

          {/* Edit-only, and the last thing on the screen for that reason: a
              row has to exist before it can be turned off, and the connect
              screen deliberately offers no such switch — see `create()`. */}
          <div className="formsec">
            <div className="formsec__title">{AVAILABILITY_TITLE}</div>
            <div className="formrow">
              <div className="formrow__label">Enabled</div>
              <div className="formrow__control">
                <div className="row" style={{ gap: "var(--sp-4)", alignItems: "center" }}>
                  <Switch on={enabled} onChange={setEnabled} />
                  <span style={{ fontSize: "var(--text-sm)", color: "var(--fg-secondary)" }}>
                    Expose this integration's tools to agents
                  </span>
                </div>
              </div>
            </div>
          </div>

          {error && (
            <div className="msgline msgline--error">
              <span className="msgline__icon">
                <Icon name="alert" size={13} />
              </span>
              <span>{error}</span>
            </div>
          )}
          {notice && !changed && (
            <div className="msgline msgline--ok">
              <span className="msgline__icon">
                <Icon name="check" size={13} />
              </span>
              <span>{notice}</span>
            </div>
          )}

          {changed && (
            <SaveBar
              creating={false}
              busy={busy}
              canSubmit={canSave}
              message={
                canSave
                  ? "You have unsaved changes."
                  : name.trim() === ""
                    ? "A name is required."
                    : // Ahead of the two below, because for a switched mode
                      // "clear them to keep the stored ones" is exactly the
                      // thing that cannot work — the stored blob belongs to the
                      // other method.
                      modeChanged
                      ? `Enter the credentials for ${mode.label} — switching the auth method replaces the stored ones.`
                      : item.has_credentials
                        ? "Fill in every credential field, or clear them to keep the stored ones."
                        : "Fill in every credential field."
              }
              onDiscard={revert}
              onSubmit={save}
            />
          )}
        </div>
      </div>
    </>
  );
}

/* --- Auth ---------------------------------------------------------------- */

function AuthSection({
  item,
  mode,
  storedMode,
  onChanged,
}: {
  item: Integration;
  /** The mode the editor is currently on, **not** the provider's mode list. */
  mode: AuthMode;
  /**
   * The mode the *row* records, for telling an unsaved switch from a saved one.
   * `undefined` when nothing in the provider's list matches what the row stored:
   * a multi-mode row written before `auth_mode` reached the wire, and a GitHub
   * row that recorded no `pat`. (The four providers whose single mode is `""`
   * *do* match, since a row recording none reads back `""` — they simply cannot
   * reach the gate, having no Auth method control to switch.)
   */
  storedMode?: AuthMode;
  onChanged(): void;
}) {
  // Per selected mode, because a provider can offer both (#513). It was
  // `provider.modes.some((m) => m.kind === "oauth")`, and Slack is the only
  // provider offering an OAuth mode *and* a token mode — so `.some` was always
  // true there and the credential check below was unreachable for the one
  // provider that needs it.
  const isOAuth = mode.kind === "oauth";
  // The section follows the Auth method control, which is unsaved; both actions
  // read the *stored* credentials. When those disagree, neither action is asking
  // a question the answer would be about.
  const modeIsUnsaved = storedMode !== undefined && storedMode.value !== mode.value;

  const [waiting, setWaiting] = useState(false);
  const [authUrl, setAuthUrl] = useState<string>();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string>();
  const [notice, setNotice] = useState<string>();

  const onChangedRef = useRef(onChanged);
  onChangedRef.current = onChanged;

  // Poll for the redirect the provider makes back to the local callback.
  useEffect(() => {
    if (!waiting) return;
    const startedAt = Date.now();
    let cancelled = false;

    const id = setInterval(async () => {
      if (Date.now() - startedAt > 5 * 60_000) {
        if (!cancelled) {
          setWaiting(false);
          setError("Timed out waiting for authorisation.");
        }
        return;
      }
      try {
        const res = await api.get<{ authenticated: boolean }>(
          `/integrations/${item.id}/auth/status`
        );
        if (cancelled || !res.authenticated) return;
        setWaiting(false);
        setNotice("Authorised.");
        onChangedRef.current();
      } catch {
        /* transient — keep polling until the timeout */
      }
    }, 2000);

    return () => {
      cancelled = true;
      clearInterval(id);
    };
  }, [waiting, item.id]);

  async function startOAuth() {
    setBusy(true);
    setError(undefined);
    setNotice(undefined);
    try {
      const res = await api.post<{ auth_url: string }>(
        `/integrations/${item.id}/auth/start`
      );
      setAuthUrl(res.auth_url);
      await openExternal(res.auth_url);
      setWaiting(true);
    } catch (err) {
      setError(describeError(err));
    } finally {
      setBusy(false);
    }
  }

  async function validate() {
    setBusy(true);
    setError(undefined);
    setNotice(undefined);
    try {
      const res = await api.post<{ valid: boolean; validated: boolean }>(
        `/integrations/${item.id}/auth/validate`
      );
      // `validated` is a hardcoded list of three types on the server
      // (`token_validate.rs`'s `REPORTS_VALIDATED`) that omits github and slack
      // even though both really do call their provider — so it says nothing
      // about whether a check happened, and the old copy here ("this provider
      // has no live check") was simply untrue for the two it omits. The 200 is
      // what carries the meaning: the credentials were accepted.
      setNotice(res.validated ? "Credentials checked and accepted." : "Credentials accepted.");
      onChangedRef.current();
    } catch (err) {
      setError(describeError(err));
    } finally {
      setBusy(false);
    }
  }

  return (
    <div className="formsec">
      <div className="formsec__title">Authorisation</div>
      <div className="formrow">
        <div className="formrow__label">Status</div>
        <div className="formrow__control">
          <div className="row" style={{ gap: "var(--sp-4)", alignItems: "center" }}>
            {/* The same word the sidebar, the toolbar and the inspector use.
                The section is still called Authorisation and its buttons still
                say Authorise, because those name the *action*; only the state
                had two names. */}
            <ConnectionBadge authenticated={item.authenticated} />
            {isOAuth ? (
              <button
                className="btn"
                onClick={startOAuth}
                disabled={busy || waiting || modeIsUnsaved}
              >
                <Icon name="external" size={13} />
                {item.authenticated ? "Re-authorise" : "Authorise"}
              </button>
            ) : (
              <button className="btn" onClick={validate} disabled={busy || modeIsUnsaved}>
                <Icon name="check" size={13} />
                {busy ? "Checking…" : "Validate credentials"}
              </button>
            )}
          </div>

          {/* Both actions read what is *stored*, while this section follows the
              Auth method control, which is unsaved state. One click on the other
              tab of a connected Slack row would otherwise check an OAuth blob
              with the bot-token action — an empty bearer, answered `not_authed`
              — or start an OAuth flow against credentials the row does not
              hold. Neither writes anything, so this is a confusing answer
              rather than data loss; it is still the wrong question to ask. */}
          {modeIsUnsaved ? (
            <div className="formrow__help">
              Save this auth method first — both actions use the credentials stored on the
              server, which are still{" "}
              {/* `?.` is for the type-checker only: `modeIsUnsaved` is false
                  whenever `storedMode` is undefined, so the arm cannot render. */}
              {storedMode?.label ?? "the previous method"}.
            </div>
          ) : isOAuth ? (
            <div className="formrow__help">
              Authorisation opens in your normal browser, not inside this window.
            </div>
          ) : null}
          {!isOAuth && !modeIsUnsaved && (
            <div className="formrow__help">
              {/* "above" since #517 moved this section below the connection
                  block — the sentence points at the credential fields, so it
                  has to follow them rather than describe where they used to
                  be. */}
              Checks the credentials already saved on the server, not any unsaved edits
              above.
            </div>
          )}

          {waiting && (
            <div className="msgline">
              <span className="msgline__icon">
                <Icon name="clock" size={13} />
              </span>
              <span style={{ flex: 1 }}>
                Waiting for you to finish in the browser…
                {authUrl && (
                  <>
                    {" "}
                    <button
                      className="btn btn--ghost"
                      style={{ height: 18, padding: "0 var(--sp-3)" }}
                      onClick={() => authUrl && openExternal(authUrl)}
                    >
                      Reopen link
                    </button>
                  </>
                )}
              </span>
              <button className="btn" onClick={() => setWaiting(false)}>
                Cancel
              </button>
            </div>
          )}
          {error && <div className="msgline msgline--error">{error}</div>}
          {notice && <div className="msgline msgline--ok">{notice}</div>}
        </div>
      </div>
    </div>
  );
}

/* --- Trigger rules -------------------------------------------------------- */

/** The wording for a provider that declares none. */
const TRIGGER_TARGETS_FALLBACK: TriggerTargets = {
  placeholder: "IDs, comma separated (blank = any)",
  help: "Conversation ids, comma-separated; empty = every conversation.",
  noun: "chat",
  filterHelp:
    "The prefix must start the message and a keyword may appear anywhere in it. Leave both empty to answer every message.",
};

/** The longest run a rule may ask for, matching the write's own bound. */
const RULE_MAX_TIMEOUT_MINUTES = 240;

/**
 * Every field the form edits, as strings — `timeout_minutes` included, because
 * a number input reports `""` mid-edit and a draft that cannot hold that has to
 * either reject a backspace or invent a zero.
 */
interface RuleDraft {
  id?: string;
  name: string;
  agent_slug: string;
  enabled: boolean;
  filter_prefix: string;
  filter_keywords: string;
  filter_chat_ids: string;
  /** Slack's allowed users (#688); carried for every provider, because the
      write is replace. */
  filter_user_ids: string;
  /** Migration 39's five (#563); "" / "0" everywhere means "the dispatcher's". */
  model: string;
  working_directory: string;
  settings_profile_id: string;
  permission_mode: string;
  timeout_minutes: string;
  /**
   * #681's pair. `task_id` is the **Linked task** picker's (#687);
   * `continue_on_reply` has no control yet (#686), so the draft only carries
   * what the stored rule holds — the write is replace, and a save that left it
   * out would turn the rule's continuation off.
   */
  task_id: string;
  continue_on_reply: boolean;
}

const BLANK_RULE: RuleDraft = {
  name: "",
  agent_slug: "",
  enabled: true,
  filter_prefix: "",
  filter_keywords: "",
  filter_chat_ids: "",
  filter_user_ids: "",
  model: "",
  working_directory: "",
  settings_profile_id: "",
  permission_mode: "",
  timeout_minutes: "",
  task_id: "",
  continue_on_reply: false,
};

/** A stored rule, as the form edits it. */
function draftOf(r: TriggerRule): RuleDraft {
  return {
    id: r.id,
    name: r.name,
    agent_slug: r.agent_slug,
    enabled: r.enabled,
    filter_prefix: r.filter_prefix,
    filter_keywords: (r.filter_keywords ?? []).join(", "),
    filter_chat_ids: (r.filter_chat_ids ?? []).join(", "),
    filter_user_ids: (r.filter_user_ids ?? []).join(", "),
    model: r.model,
    working_directory: r.working_directory,
    settings_profile_id: r.settings_profile_id,
    permission_mode: r.permission_mode,
    timeout_minutes: r.timeout_minutes > 0 ? String(r.timeout_minutes) : "",
    task_id: r.task_id,
    continue_on_reply: r.continue_on_reply,
  };
}

/**
 * The body every write of a rule sends.
 *
 * `POST`/`PUT /integrations/{id}/triggers` is **replace, not preserve**: every
 * field of the request decodes a missing key as its zero value, so a body that
 * names twelve of the thirteen columns resets the thirteenth. That is what made the
 * row's *enabled* switch erase a rule's model, working directory, profile,
 * permission mode and timeout — it sent six.
 *
 * **The type is the shared thing, and the two builders are not one function.**
 * A form save has to normalise what was typed; the row's toggle must not
 * normalise anything, because it edits one boolean and the user never opened
 * the controls the rest of the fields belong to. Passing the stored row through
 * the form's builder would mean `.trim()` on seven fields and a
 * join-then-split on two — and `filter_prefix` is stored **untrimmed** and
 * matched as an exact byte prefix, so a stored `"@bot "` would silently become
 * `"@bot"` on an unrelated on/off flick and start firing on `"@bothersome"`.
 * `RuleWrite` is what keeps the two in step: omit a key from either and `tsc`
 * fails, which is the guard the single function was there to provide.
 */
interface RuleWrite {
  name: string;
  agent_slug: string;
  enabled: boolean;
  filter_prefix: string;
  filter_keywords: string[] | null;
  filter_chat_ids: string[] | null;
  filter_user_ids: string[] | null;
  model: string;
  working_directory: string;
  settings_profile_id: string;
  permission_mode: string;
  timeout_minutes: number;
  task_id: string;
  continue_on_reply: boolean;
}

/** From the form: what was typed, normalised. */
function ruleBody(d: RuleDraft): RuleWrite {
  return {
    name: d.name.trim(),
    agent_slug: d.agent_slug.trim(),
    enabled: d.enabled,
    filter_prefix: d.filter_prefix.trim(),
    filter_keywords: splitList(d.filter_keywords),
    filter_chat_ids: splitList(d.filter_chat_ids),
    filter_user_ids: splitList(d.filter_user_ids),
    model: d.model.trim(),
    working_directory: d.working_directory.trim(),
    settings_profile_id: d.settings_profile_id.trim(),
    permission_mode: d.permission_mode.trim(),
    timeout_minutes: Number(d.timeout_minutes) || 0,
    task_id: d.task_id,
    continue_on_reply: d.continue_on_reply,
  };
}

/** From the stored row: every field verbatim, and only `enabled` changed. */
function ruleBodyToggled(r: TriggerRule, enabled: boolean): RuleWrite {
  return {
    name: r.name,
    agent_slug: r.agent_slug,
    enabled,
    filter_prefix: r.filter_prefix,
    filter_keywords: r.filter_keywords,
    filter_chat_ids: r.filter_chat_ids,
    filter_user_ids: r.filter_user_ids,
    model: r.model,
    working_directory: r.working_directory,
    settings_profile_id: r.settings_profile_id,
    permission_mode: r.permission_mode,
    timeout_minutes: r.timeout_minutes,
    task_id: r.task_id,
    continue_on_reply: r.continue_on_reply,
  };
}

/** Whether a stored rule lacks the target list its provider requires (#674). */
function missingTargets(r: TriggerRule, targets: TriggerTargets): boolean {
  return !!targets.required && !(r.filter_chat_ids ?? []).some((id) => id !== "");
}

/** Whether a stored rule lists none of the users its provider asks for (#688). */
function missingSenders(r: TriggerRule, senders: TriggerSenders | undefined): boolean {
  return !!senders && !(r.filter_user_ids ?? []).some((id) => id.trim() !== "");
}

/**
 * Whether a rule would run unlinked with a mode the runner always refuses
 * (#791). An unlinked rule passes `PermissionGate::NotFull` (#694), so
 * `bypass` can only end in the error reply; the write refuses to store it.
 */
function bypassUnlinked(r: { task_id: string; permission_mode: string }): boolean {
  return r.task_id === "" && r.permission_mode === "bypass";
}

function splitList(v: string): string[] | null {
  const parts = v
    .split(",")
    .map((s) => s.trim())
    .filter(Boolean);
  return parts.length > 0 ? parts : null;
}

function TriggerRules({
  integrationId,
  provider,
}: {
  integrationId: string;
  provider: Provider;
}) {
  const rules = useResource(
    (signal) =>
      api.get<TriggerRule[] | null>(`/integrations/${integrationId}/triggers`, signal),
    [integrationId]
  );
  const agents = useResource(
    (signal) => api.get<Agent[] | null>("/agents", signal),
    []
  );
  // Profiles are optional — an install with none answers 404 rather than an
  // empty list, and a rule with no profile is the normal case, so a failed read
  // hides the picker instead of failing the section. `NewChatBar` does the same.
  const profiles = useResource(
    (signal) =>
      api
        .get<ClaudeSettingsProfile[] | null>("/claude-settings/profiles", signal)
        .catch(() => null),
    []
  );
  // Optional for the same reason profiles are: a rule with no linked task is
  // the normal case, so a failed read must not fail the section. A failure
  // resolves to `undefined`, the same value as "not loaded yet", which is what
  // keeps it from being read as "every linked task is missing" — see
  // `linkedTask`.
  const tasks = useResource(
    (signal) => api.get<ScheduledTask[] | null>("/tasks", signal).catch(() => undefined),
    []
  );
  const picker = useDirPicker();
  // One `users.list` walk per integration for as long as the section is open,
  // shared by every rule edited in it (#689): Slack allows about 20 a minute.
  // A failure is forgotten, so Retry asks again.
  const userCache = useRef(new Map<string, Promise<SlackUser[] | null>>());
  const loadUsers = useCallback((id: string) => {
    const cache = userCache.current;
    let pending = cache.get(id);
    if (!pending) {
      pending = api.get<SlackUser[] | null>(`/integrations/${encodeURIComponent(id)}/slack/users`);
      pending.catch(() => cache.delete(id));
      cache.set(id, pending);
    }
    return pending;
  }, []);

  const [draft, setDraft] = useState<RuleDraft>();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string>();
  const [confirmDelete, setConfirmDelete] = useState<string>();

  const list = rules.data ?? [];
  const agentList = agents.data ?? [];
  const profileList = profiles.data ?? [];
  // `undefined` is both "still loading" and "the read failed"; a Go `null` is
  // a loaded, empty list.
  const tasksLoaded = tasks.data !== undefined;
  const taskList = tasks.data ?? [];
  const targets = provider.triggerTargets ?? TRIGGER_TARGETS_FALLBACK;
  const senders = provider.triggerSenders;

  async function run(action: () => Promise<unknown>) {
    setBusy(true);
    setError(undefined);
    try {
      await action();
      rules.reload();
    } catch (err) {
      setError(describeError(err));
    } finally {
      setBusy(false);
    }
  }

  function save(d: RuleDraft) {
    const body = ruleBody(d);
    return run(async () => {
      if (d.id) {
        await api.put(`/integrations/${integrationId}/triggers/${d.id}`, body);
      } else {
        await api.post(`/integrations/${integrationId}/triggers`, body);
      }
      setDraft(undefined);
    });
  }

  return (
    <div className="formsec">
      <div className="formsec__title">Trigger rules</div>
      <div className="formrow__help">
        An inbound message matching a rule starts the chosen agent, or the rule's linked
        task. Rules are evaluated in order and a message only fires the first that matches.
      </div>

      <div className="grouplist">
        {list.length === 0 && !draft && (
          <div className="rulerow">
            <span style={{ color: "var(--fg-tertiary)", fontSize: "var(--text-sm)" }}>
              {rules.loading ? "Loading…" : "No rules — inbound messages are ignored."}
            </span>
          </div>
        )}

        {list.map((r) =>
          draft?.id === r.id ? (
            <RuleForm
              key={r.id}
              draft={draft}
              agents={agentList}
              profiles={profileList}
              tasks={taskList}
              tasksLoaded={tasksLoaded}
              targets={targets}
              senders={senders}
              integrationId={integrationId}
              loadUsers={loadUsers}
              browse={picker.browse}
              busy={busy}
              onChange={setDraft}
              onCancel={() => setDraft(undefined)}
              onSave={() => save(draft)}
            />
          ) : (
            <div className="rulerow" key={r.id}>
              <div className="rulerow__body">
                <span style={{ fontWeight: 500 }}>{r.name || "Untitled rule"}</span>
                <span className="rulerow__meta">
                  <RuleTarget rule={r} tasks={taskList} tasksLoaded={tasksLoaded} />
                  {r.filter_prefix && <span>prefix “{r.filter_prefix}”</span>}
                  {r.filter_keywords && r.filter_keywords.length > 0 && (
                    <span>keywords: {r.filter_keywords.join(", ")}</span>
                  )}
                  {r.filter_chat_ids && r.filter_chat_ids.length > 0 && (
                    <span>
                      {r.filter_chat_ids.length} {targets.noun} filter(s)
                    </span>
                  )}
                  {senders && r.filter_user_ids && r.filter_user_ids.length > 0 && (
                    <span>{r.filter_user_ids.length} allowed user(s)</span>
                  )}
                  {/* The execution settings, and only the ones this rule
                      actually overrides: a chip per default would be five chips
                      on every row saying nothing. */}
                  {ruleChips(r, profileList).map((c) => (
                    <span className="badge" key={c}>
                      {c}
                    </span>
                  ))}
                </span>
                {/* A rule stored before the list was required (#674) reads
                    back off and empty. The write refuses to turn it on, so
                    the switch is shut and this line is its reason. */}
                {missingTargets(r, targets) && (
                  <div className="msgline msgline--warn">
                    <span className="msgline__icon">
                      <Icon name="alert" size={13} />
                    </span>
                    <span>{targets.required?.off}</span>
                  </div>
                )}
                {/* A Slack rule with no allowed users answers nobody (#688),
                    whatever its switch says: one stored before the list existed
                    is still on. The switch stays usable, so it can be turned
                    off, and turning it on is refused by the write, whose 422
                    shows in this section's error line. */}
                {missingSenders(r, senders) && (
                  <div className="msgline msgline--warn">
                    <span className="msgline__icon">
                      <Icon name="alert" size={13} />
                    </span>
                    <span>{senders?.off}</span>
                  </div>
                )}
                {/* A rule stored as Bypass with no linked task is refused on
                    every run (#694), and the write now refuses to save it back
                    (#791), so the row says why rather than leaving the user
                    with a generic error reply. */}
                {bypassUnlinked(r) && (
                  <div className="msgline msgline--warn">
                    <span className="msgline__icon">
                      <Icon name="alert" size={13} />
                    </span>
                    <span>
                      Set to Bypass with no linked task, so every run is refused. Edit the rule
                      to choose another permission mode or link a task.
                    </span>
                  </div>
                )}
              </div>
              {confirmDelete === r.id ? (
                <span className="confirm">
                  {DESTROY} {r.name || "Untitled rule"}?
                  <button className="btn btn--ghost" onClick={() => setConfirmDelete(undefined)}>
                    Cancel
                  </button>
                  <button
                    className="btn btn--danger"
                    disabled={busy}
                    onClick={() =>
                      run(async () => {
                        await api.del(`/integrations/${integrationId}/triggers/${r.id}`);
                        setConfirmDelete(undefined);
                      })
                    }
                  >
                    {DESTROY}
                  </button>
                </span>
              ) : (
                <>
                  <Switch
                    on={r.enabled}
                    disabled={busy || missingTargets(r, targets)}
                    /* The write is replace, so the body carries every column —
                       and carries it verbatim, because this control edits one
                       boolean. See `RuleWrite`. */
                    onChange={(on) =>
                      run(() =>
                        api.put(
                          `/integrations/${integrationId}/triggers/${r.id}`,
                          ruleBodyToggled(r, on)
                        )
                      )
                    }
                  />
                  <button
                    className="iconbtn"
                    title="Edit"
                    onClick={() => setDraft(draftOf(r))}
                  >
                    <Icon name="edit" size={13} />
                  </button>
                  <button
                    className="iconbtn"
                    title={DESTROY}
                    onClick={() => setConfirmDelete(r.id)}
                  >
                    <Icon name="trash" size={13} />
                  </button>
                </>
              )}
            </div>
          )
        )}

        {draft && !draft.id && (
          <RuleForm
            draft={draft}
            agents={agentList}
            profiles={profileList}
            tasks={taskList}
            tasksLoaded={tasksLoaded}
            targets={targets}
            senders={senders}
            integrationId={integrationId}
            loadUsers={loadUsers}
            browse={picker.browse}
            busy={busy}
            onChange={setDraft}
            onCancel={() => setDraft(undefined)}
            onSave={() => save(draft)}
          />
        )}
      </div>

      {!draft && (
        <button
          className="btn"
          style={{ alignSelf: "flex-start" }}
          onClick={() => setDraft({ ...BLANK_RULE })}
        >
          <Icon name="plus" size={13} />
          New rule
        </button>
      )}

      {error && <div className="msgline msgline--error">{error}</div>}
      {/* The in-app directory browser, for when the native dialog is
          unavailable — `DirField` renders the input, not this. */}
      {picker.browser}
    </div>
  );
}

/**
 * What a rule's task link resolves to (#687).
 *
 * `trigger_rules.task_id` has no foreign key and deleting a task does not
 * clear it, so a stored id can name nothing. That is reported, never hidden —
 * and only once the task list has actually loaded, because "not in a list that
 * has not arrived" is not "missing".
 */
type LinkedTask =
  | { kind: "none" }
  | { kind: "unknown" }
  | { kind: "missing" }
  | { kind: "found"; task: ScheduledTask };

function linkedTask(taskId: string, tasks: ScheduledTask[], loaded: boolean): LinkedTask {
  if (!taskId) return { kind: "none" };
  const task = tasks.find((t) => t.id === taskId);
  if (task) return { kind: "found", task };
  return loaded ? { kind: "missing" } : { kind: "unknown" };
}

/** A rule row's `→` target: the linked task when there is one, else the agent. */
function RuleTarget({
  rule,
  tasks,
  tasksLoaded,
}: {
  rule: TriggerRule;
  tasks: ScheduledTask[];
  tasksLoaded: boolean;
}) {
  const link = linkedTask(rule.task_id, tasks, tasksLoaded);
  if (link.kind === "none") return <span>→ {rule.agent_slug || "no agent"}</span>;
  return (
    <>
      <span>→ task: {link.kind === "found" ? link.task.name || link.task.id : rule.task_id}</span>
      {link.kind === "found" && link.task.status === "paused" && (
        <span className="badge badge--amber">paused</span>
      )}
      {link.kind === "missing" && <span className="badge badge--amber">missing</span>}
    </>
  );
}

/**
 * The non-default execution settings of a rule, as short chips.
 *
 * A profile is named rather than shown as its id: the id is a uuid, and a row
 * that reads `profile: 6f1c…` tells the user nothing they can act on. An id the
 * profile list does not hold is still reported — the profile may have been
 * deleted, and hiding the chip would hide the reason the rule behaves oddly.
 */
function ruleChips(r: TriggerRule, profiles: ClaudeSettingsProfile[]): string[] {
  const out: string[] = [];
  if (r.model) out.push(`model: ${r.model}`);
  if (r.permission_mode) out.push(`permissions: ${permissionLabel(r.permission_mode)}`);
  if (r.working_directory) out.push(`dir: ${r.working_directory}`);
  if (r.settings_profile_id) {
    const p = profiles.find((x) => x.id === r.settings_profile_id);
    out.push(`profile: ${p?.name ?? r.settings_profile_id}`);
  }
  if (r.timeout_minutes > 0) out.push(`timeout: ${r.timeout_minutes}m`);
  return out;
}

function RuleForm({
  draft,
  agents,
  profiles,
  tasks,
  tasksLoaded,
  targets,
  senders,
  integrationId,
  loadUsers,
  browse,
  busy,
  onChange,
  onCancel,
  onSave,
}: {
  draft: RuleDraft;
  agents: Agent[];
  profiles: ClaudeSettingsProfile[];
  tasks: ScheduledTask[];
  /** False while the task list is loading, and when its read failed. */
  tasksLoaded: boolean;
  targets: TriggerTargets;
  /** Set when the provider has an allowed-users list (#688). */
  senders: TriggerSenders | undefined;
  /** The integration the rule belongs to, and its member list (#689). */
  integrationId: string;
  loadUsers(integrationId: string): Promise<SlackUser[] | null>;
  browse: ReturnType<typeof useDirPicker>["browse"];
  busy: boolean;
  onChange(d: RuleDraft): void;
  onCancel(): void;
  onSave(): void;
}) {
  const agent = agents.find((a) => a.slug === draft.agent_slug);
  /**
   * **A rule's model is not `NewChatBar`'s, and the precedence is inverted.**
   *
   * The chat path takes the agent's model and ignores the chat's (#299), which
   * is why that picker locks itself when the agent names one. A trigger fires a
   * *headless* run, and `agent_run.rs::headless_spec` says the opposite in as
   * many words — "The caller's model wins over the agent's own" — writing the
   * rule's model over the agent's whenever it is set;
   * `dispatcher.rs::run_inputs_carries_the_rules_settings_and_its_timeout`
   * pins it by asserting a rule's `opus` on an agent that already carried a
   * model. So locking here would grey out a setting the backend honours, and
   * caption it with a model different from the one that would run.
   *
   * What survives of "from agent" is the *default* option's wording: with no
   * model of its own the rule really does run the agent's, and naming it is
   * the honest half of what the lock was for.
   */
  const agentModel = agent?.model ?? "";
  const link = linkedTask(draft.task_id, tasks, tasksLoaded);
  const timeout = Number(draft.timeout_minutes);
  const timeoutValid =
    draft.timeout_minutes === "" ||
    (Number.isInteger(timeout) && timeout >= 0 && timeout <= RULE_MAX_TIMEOUT_MINUTES);
  // The provider's required list (#674), checked as the write checks it.
  const required = targets.required;
  const targetIds = splitList(draft.filter_chat_ids) ?? [];
  const targetsMissing = !!required && targetIds.length === 0;
  const targetsInvalid = required ? targetIds.filter((id) => !required.pattern.test(id)) : [];
  // The provider's allowed users (#688), checked as the write checks them: an
  // entry must be a user id either way, and the list may be empty only while
  // the rule is off.
  const senderIds = splitList(draft.filter_user_ids) ?? [];
  const sendersInvalid = senders ? senderIds.filter((id) => !senders.pattern.test(id)) : [];
  const sendersMissing = !!senders && draft.enabled && senderIds.length === 0;
  // A stored unlinked bypass rule stays visible and editable, but cannot be
  // saved until its mode changes or a task is linked (#791).
  const unlinkedBypass = bypassUnlinked(draft);
  const ready =
    draft.name.trim() !== "" &&
    draft.agent_slug.trim() !== "" &&
    timeoutValid &&
    !targetsMissing &&
    targetsInvalid.length === 0 &&
    !sendersMissing &&
    sendersInvalid.length === 0 &&
    !unlinkedBypass;

  return (
    <div className="rulerow" style={{ flexDirection: "column", alignItems: "stretch", gap: "var(--sp-4)" }}>
      <div className="row" style={{ gap: "var(--sp-3)" }}>
        <label className="field field--sm" style={{ flex: 1 }}>
          <input
            autoFocus
            value={draft.name}
            onChange={(e) => onChange({ ...draft, name: e.target.value })}
            placeholder="Rule name"
            spellCheck={false}
          />
        </label>
        {agents.length > 0 ? (
          <Dropdown
            small
            value={draft.agent_slug}
            onChange={(v) => onChange({ ...draft, agent_slug: v })}
            placeholder="Choose an agent…"
            options={[
              { value: "", label: "Choose an agent…" },
              ...agents.map((a) => ({ value: a.slug, label: a.name })),
            ]}
          />
        ) : (
          <label className="field field--sm" style={{ flex: 1 }}>
            <input
              value={draft.agent_slug}
              onChange={(e) => onChange({ ...draft, agent_slug: e.target.value })}
              placeholder="agent-slug"
              className="mono"
              spellCheck={false}
            />
          </label>
        )}
      </div>

      {/* The rule→task link (#687). The stored id stays an option whatever the
          task list says — missing, or not loaded — so a save that leaves this
          control alone sends it back unchanged, which the update accepts. */}
      <div className="row" style={{ gap: "var(--sp-3)" }}>
        <Dropdown
          small
          value={draft.task_id}
          onChange={(task_id) => onChange({ ...draft, task_id })}
          ariaLabel="Linked task"
          label={`Task: ${
            link.kind === "none"
              ? "none"
              : link.kind === "found"
              ? link.task.name || link.task.id
              : link.kind === "missing"
              ? `${draft.task_id} (missing)`
              : draft.task_id
          }`}
          options={[
            { value: "", label: "No task" },
            ...(link.kind === "missing"
              ? [{ value: draft.task_id, label: `${draft.task_id} (missing)` }]
              : link.kind === "unknown"
              ? [{ value: draft.task_id, label: draft.task_id }]
              : []),
            ...tasks.map((t) => ({
              value: t.id,
              label: `${t.name || t.id}${t.status === "paused" ? " (paused)" : ""}`,
            })),
          ]}
        />
      </div>
      <div className="formrow__help">
        A linked task runs in place of this rule's agent and settings, with the message
        passed to it as data. The settings below apply only while no task is linked.
      </div>
      {link.kind === "found" && link.task.status === "paused" && (
        <div className="msgline msgline--warn">
          <span className="msgline__icon">
            <Icon name="alert" size={13} />
          </span>
          <span>This task is paused, so a matching message starts nothing.</span>
        </div>
      )}
      {link.kind === "missing" && (
        <div className="msgline msgline--warn">
          <span className="msgline__icon">
            <Icon name="alert" size={13} />
          </span>
          <span>The linked task no longer exists. Choose another, or No task.</span>
        </div>
      )}

      <div className="row" style={{ gap: "var(--sp-3)" }}>
        <label className="field field--sm" style={{ flex: 1 }}>
          <input
            value={draft.filter_prefix}
            onChange={(e) => onChange({ ...draft, filter_prefix: e.target.value })}
            placeholder="Prefix, e.g. /ask"
            spellCheck={false}
          />
        </label>
        <label className="field field--sm" style={{ flex: 1 }}>
          <input
            value={draft.filter_keywords}
            onChange={(e) => onChange({ ...draft, filter_keywords: e.target.value })}
            placeholder="Keywords, comma separated"
            spellCheck={false}
          />
        </label>
      </div>
      <div className="formrow__help">{targets.filterHelp}</div>

      <div className="row" style={{ gap: "var(--sp-3)" }}>
        <label className="field field--sm" style={{ flex: 1 }}>
          <input
            value={draft.filter_chat_ids}
            onChange={(e) => onChange({ ...draft, filter_chat_ids: e.target.value })}
            placeholder={targets.placeholder}
            className="mono"
            spellCheck={false}
          />
        </label>
      </div>
      <div className="formrow__help">{targets.help}</div>
      {required && targetsInvalid.length > 0 && (
        <div className="msgline msgline--error">
          {required.invalid} {targetsInvalid.map((id) => `“${id}”`).join(", ")}.
        </div>
      )}

      {/* Who may start a run (#688), picked from the workspace's members
          (#689). The draft keeps the list as the text the fallback field
          edits; the picker reads and writes it as ids, so the two are one
          value and whatever was typed before the list loaded is still there. */}
      {senders && (
        <>
          <SlackUserPicker
            integrationId={integrationId}
            value={senderIds}
            onChange={(ids) => onChange({ ...draft, filter_user_ids: ids.join(", ") })}
            load={loadUsers}
            idPattern={senders.pattern}
            fallback={
              <div className="row" style={{ gap: "var(--sp-3)" }}>
                <label className="field field--sm" style={{ flex: 1 }}>
                  <input
                    value={draft.filter_user_ids}
                    onChange={(e) => onChange({ ...draft, filter_user_ids: e.target.value })}
                    placeholder={senders.placeholder}
                    aria-label="Allowed users"
                    className="mono"
                    spellCheck={false}
                  />
                </label>
              </div>
            }
          />
          <div className="formrow__help">{senders.help}</div>
          {sendersInvalid.length > 0 && (
            <div className="msgline msgline--error">
              {senders.invalid} {sendersInvalid.map((id) => `“${id}”`).join(", ")}.
            </div>
          )}
        </>
      )}

      {/* The execution settings a rule may override (#563). Every one is
          optional: left alone, the run gets whatever the dispatcher already
          does, which is what a rule written before migration 39 reads back as.

          `flexWrap`, unlike the rows above it: this row carries four controls
          whose triggers are as wide as the value they show, so a long model id
          or profile name pushes the last one out of the pane rather than
          shrinking. The rows above hold two flexible inputs and cannot. */}
      <div className="row" style={{ gap: "var(--sp-3)", flexWrap: "wrap" }}>
        <Dropdown
          small
          value={draft.model}
          onChange={(model) => onChange({ ...draft, model })}
          ariaLabel="Model"
          label={`Model: ${draft.model || (agentModel ? `${agentModel} (from agent)` : "default")}`}
          /* `withCurrent` over a list that *already* carries the empty option,
             never prepended beside it: its own empty case is worded
             "Unset — server default", so calling it on a list without one
             yields two options keyed `""` — duplicate React keys, and two rows
             both `aria-selected`, on the default state of every new rule. */
          options={withCurrent(
            [
              {
                value: "",
                label: agentModel ? `Agent's model (${agentModel})` : "Default model",
              },
              ...MODELS,
            ],
            draft.model
          )}
        />
        <Dropdown
          small
          value={draft.permission_mode}
          onChange={(permission_mode) => onChange({ ...draft, permission_mode })}
          ariaLabel="Permission mode"
          label={`Permissions: ${draft.permission_mode ? permissionLabel(draft.permission_mode) : "default"}`}
          /* Bypass is not offered while no task is linked (#791): an unlinked
             rule runs under PermissionGate::NotFull and is refused on every
             run. `withCurrent` still keeps a stored bypass visible so the
             control names the value the warning below says cannot be saved. */
          options={withCurrent(
            [
              { value: "", label: "Default permissions" },
              ...(draft.task_id
                ? PERMISSION_MODES
                : PERMISSION_MODES.filter((m) => m.value !== "bypass")),
            ],
            draft.permission_mode
          ).map((o) =>
            o.value === "bypass" && !draft.task_id
              ? { ...o, label: "Bypass — needs a linked task" }
              : o
          )}
        />
        {/* An empty profile list means an install with no profiles, and a
            picker whose only option is "none" is a control that does nothing.
            `NewChatBar` hides it on the same terms. */}
        {profiles.length > 0 && (
          <Dropdown
            small
            value={draft.settings_profile_id}
            onChange={(settings_profile_id) => onChange({ ...draft, settings_profile_id })}
            ariaLabel="Claude settings profile"
            label={`Settings: ${
              profiles.find((p) => p.id === draft.settings_profile_id)?.name ?? "default"
            }`}
            options={[
              { value: "", label: "Default profile" },
              ...profiles.map((p) => ({
                value: p.id,
                label: p.is_default ? `${p.name} (default)` : p.name,
              })),
            ]}
          />
        )}
        <label className="field field--sm" style={{ width: 150 }}>
          <input
            type="number"
            min={0}
            max={RULE_MAX_TIMEOUT_MINUTES}
            value={draft.timeout_minutes}
            onChange={(e) => onChange({ ...draft, timeout_minutes: e.target.value })}
            placeholder="Timeout (min)"
            aria-label="Timeout in minutes"
          />
        </label>
      </div>

      {!draft.task_id && (
        <div className="formrow__help">
          Bypass isn't available without a linked task: an unlinked rule always runs with
          permission checks on. A linked rule runs its task, whose own Permission mode decides
          whether checks are skipped; only Full skips them.
        </div>
      )}

      <div className="row" style={{ gap: "var(--sp-3)" }}>
        <DirField
          compact
          value={draft.working_directory}
          onChange={(working_directory) => onChange({ ...draft, working_directory })}
          title="Choose working directory"
          placeholder="Working directory (agent default)"
          browse={browse}
        />
      </div>

      {!timeoutValid && (
        <div className="msgline msgline--error">
          Timeout must be a whole number of minutes between 0 and{" "}
          {RULE_MAX_TIMEOUT_MINUTES}.
        </div>
      )}

      {/* Why Save is shut, in text beside it: a disabled button shows no
          tooltip. */}
      {required && targetsMissing && (
        <div className="msgline msgline--warn">
          <span className="msgline__icon">
            <Icon name="alert" size={13} />
          </span>
          <span>{required.missing}</span>
        </div>
      )}
      {senders && sendersMissing && (
        <div className="msgline msgline--warn">
          <span className="msgline__icon">
            <Icon name="alert" size={13} />
          </span>
          <span>{senders.missing}</span>
        </div>
      )}
      {unlinkedBypass && (
        <div className="msgline msgline--warn">
          <span className="msgline__icon">
            <Icon name="alert" size={13} />
          </span>
          <span>
            This rule is set to Bypass but has no linked task, so every run is refused.
            Choose another permission mode or link a task.
          </span>
        </div>
      )}

      <div className="row" style={{ gap: "var(--sp-4)", alignItems: "center" }}>
        <Switch on={draft.enabled} onChange={(v) => onChange({ ...draft, enabled: v })} />
        <span style={{ fontSize: "var(--text-sm)", color: "var(--fg-secondary)", flex: 1 }}>
          Enabled
        </span>
        <button className="btn btn--ghost" onClick={onCancel}>
          Cancel
        </button>
        <button className="btn btn--primary" onClick={onSave} disabled={!ready || busy}>
          {draft.id ? "Save rule" : "Add rule"}
        </button>
      </div>
    </div>
  );
}

/* --- Inbound: Slack Socket Mode, Telegram long polling -------------------- */

/** How often the row is re-read while the connection is meant to be up. */
const INBOUND_POLL_MS = 5_000;
/**
 * How long to keep reading after a toggle, so the badge follows the worker
 * coming up or going down.
 *
 * A window rather than a predicate over `inbound_status`, and the reason is in
 * the backend: `update_inbound` deliberately never clears that column — "a
 * disable that cleared the status would erase the reason the user is looking
 * at" — and the worker is its only other writer. So "poll while the status is
 * non-empty" has no false state to reach: a row that errored once and was
 * turned off would read itself every five seconds for as long as its pane
 * stayed open, and would start doing it on mount, unprompted.
 */
const INBOUND_SETTLE_MS = 20_000;

/**
 * The inbound switch and what the worker last reported (#566, #569), for
 * either transport: `copy` is the provider's catalog entry (#676).
 *
 * Self-contained, like `TriggerRules`: it re-reads the one
 * row it renders rather than asking the detail pane to reload, so a poll for a
 * reconnect does not re-fetch the whole list — and, more to the point, does not
 * re-seed the form the user may be typing in.
 */
function InboundPanel({ item, copy }: { item: Integration; copy: InboundCopy }) {
  /**
   * `updated_at` and the token flag are deps, not decoration.
   *
   * `IntegrationDetail` is keyed on the integration id, so a save calls
   * `onChanged()` without remounting this subtree — and `current` prefers
   * `row.data` once the first fetch lands. Keyed on `item.id` alone, the row a
   * user has *just stored their first app token on* would keep answering from
   * the fetch made before it, leaving the switch disabled under its
   * "store a token above" line with no way back but selecting another row. The
   * poll cannot rescue it either: it is off precisely while inbound is.
   * `updated_at` moves on every `PUT /api/integrations/{id}`, so it covers a
   * token added, replaced or dropped.
   */
  const row = useResource(
    (signal) => api.get<Integration>(`/integrations/${item.id}`, signal),
    [item.id, item.updated_at, item[copy.tokenFlag]]
  );
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string>();

  // The prop is the value the detail pane was rendered with; the resource is
  // the fresher one once it lands. Falling back to the prop is what keeps the
  // switch from flicking to "off" for one frame on every mount.
  const current = row.data ?? item;
  const on = current.inbound_enabled;
  const hasToken = current[copy.tokenFlag];
  // Gate the *turning-on*, not the control (#474): a row that is already on
  // and has since lost its token is exactly the row whose owner wants to turn
  // it off. The backend agrees — it refuses `enabled: true` without a token and
  // never refuses a disable on that axis.
  const canTurnOn = hasToken;

  // While the connection is meant to be up, plus a settle window after either
  // toggle. Gating on `on` alone stops the poll in the same tick as the switch,
  // and the one read `toggle` makes is issued before the worker has torn down —
  // so the badge would sit on "Connected" beside an off switch.
  const [settleUntil, setSettleUntil] = useState(0);
  usePoll(row.reload, INBOUND_POLL_MS, on || Date.now() < settleUntil);

  async function toggle(next: boolean) {
    if (next && !canTurnOn) return;
    setBusy(true);
    setError(undefined);
    try {
      await api.put(`/integrations/${item.id}/inbound`, { enabled: next });
      setSettleUntil(Date.now() + INBOUND_SETTLE_MS);
      row.reload();
    } catch (err) {
      setError(describeError(err));
    } finally {
      setBusy(false);
    }
  }

  const badge = inboundState(current.inbound_status);

  return (
    <div className="formsec">
      <div className="formsec__title">{INBOUND_TITLE}</div>
      <div className="formrow">
        <div className="formrow__label">{copy.label}</div>
        <div className="formrow__control">
          <div className="row" style={{ gap: "var(--sp-4)", alignItems: "center" }}>
            <Switch on={on} disabled={busy || (!canTurnOn && !on)} onChange={toggle} />
            <span
              className={badge.tone ? `badge ${badge.tone}` : "badge"}
              /* The worker's last failure, on the badge that reports it. An
                 empty title renders no tooltip at all, which is right: there is
                 nothing to say about a connection that is working. */
              title={current.inbound_error || undefined}
            >
              {badge.label}
            </span>
          </div>

          <div className="formrow__help">{copy.help}</div>

          {!canTurnOn && (
            /* A disabled `Switch` receives no mouse events, so it deliberately
               carries no `title` — the reason it is shut has to live beside it. */
            <div className="msgline">
              <span className="msgline__icon">
                <Icon name="alert" size={13} />
              </span>
              <span>{copy.needsToken}</span>
            </div>
          )}
          {current.inbound_error && (
            <div className="msgline msgline--error">{current.inbound_error}</div>
          )}
          {error && <div className="msgline msgline--error">{error}</div>}
          {row.error && <div className="msgline msgline--error">{row.error}</div>}
        </div>
      </div>
    </div>
  );
}

/* --- Inspector ----------------------------------------------------------- */

function ConnectedInspector({
  item,
  provider,
  tools,
}: {
  item: Integration;
  provider: Provider | undefined;
  tools: AvailableTool[];
}) {
  const mine = tools.filter((t) => t.integration_id === item.id);
  const services = Object.entries(item.services ?? {});
  const enabledServices = services.filter(([, s]) => s.enabled);

  return (
    <>
      <InspGroup title="Status">
        <InspRow label="State">
          <ConnectionBadge authenticated={item.authenticated} />
        </InspRow>
        <InspRow label="Enabled">{item.enabled ? "Yes" : "No"}</InspRow>
        <InspRow label="Provider">{provider?.label ?? item.type}</InspRow>
        {/* The row's own mode, and `find` rather than `modeFor` for the same
            reason the gate uses it: this is a *report*, so where the editor may
            fall back to a first mode in order to render some fields, this must
            not — `modeFor` would label a legacy Slack row (`auth_mode: ""`)
            "Bot token" whatever it actually uses, which is the exact wrong
            label #513 removed from this row. The em-dash is the honest answer
            for a row that records nothing. */}
        <InspRow label="Auth">
          {provider?.modes.find((m) => m.value === item.auth_mode)?.label ?? "—"}
        </InspRow>
      </InspGroup>

      <InspGroup title="Access">
        <InspRow label="Services">
          <span className="tnum">
            {enabledServices.length} / {services.length || provider?.services.length || 0}
          </span>
        </InspRow>
        <InspRow label="Tools granted">
          <span className="tnum">{countTools(item.services)}</span>
        </InspRow>
        <InspRow label="Live tools">
          <span className="tnum">{mine.length}</span>
        </InspRow>
      </InspGroup>

      {enabledServices.length > 0 && (
        <InspGroup title="Enabled services">
          <div style={{ display: "flex", flexWrap: "wrap", gap: 4 }}>
            {enabledServices.map(([key]) => (
              <span key={key} className="badge">
                {provider?.services.find((s) => s.key === key)?.label ?? key}
              </span>
            ))}
          </div>
        </InspGroup>
      )}

      <InspGroup title="History">
        <InspRow label="Added">
          <span title={dateTime(item.created_at)}>{relativeTime(item.created_at)}</span>
        </InspRow>
        <InspRow label="Updated">
          <span title={dateTime(item.updated_at)}>{relativeTime(item.updated_at)}</span>
        </InspRow>
        <InspRow label="ID">
          <span className="mono" style={{ fontSize: "var(--text-xs)" }}>
            {item.id}
          </span>
        </InspRow>
      </InspGroup>
    </>
  );
}

function ProviderInspector({ provider }: { provider: Provider }) {
  const toolCount = provider.services.reduce((n, s) => n + s.tools.length, 0);
  return (
    <>
      <InspGroup title="Status">
        <InspRow label="State">
          <span className="badge">Not set up</span>
        </InspRow>
        <InspRow label="Provider">{provider.label}</InspRow>
        <InspRow label="Auth">
          {provider.modes.map((m) => m.label).join(" or ")}
        </InspRow>
      </InspGroup>
      <InspGroup title="Offers">
        <InspRow label="Services">
          <span className="tnum">{provider.services.length}</span>
        </InspRow>
        <InspRow label="Tools">
          <span className="tnum">{toolCount}</span>
        </InspRow>
        <InspRow label="Triggers">{provider.supportsTriggers ? "Yes" : "No"}</InspRow>
      </InspGroup>
      <InspGroup title="Services">
        <div style={{ display: "flex", flexWrap: "wrap", gap: 4 }}>
          {provider.services.map((s) => (
            <span key={s.key} className="badge">
              {s.label}
            </span>
          ))}
        </div>
      </InspGroup>
    </>
  );
}
