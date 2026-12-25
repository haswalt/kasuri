import { useState } from 'react'
import type { Json } from '../../../../packages/contracts/src/index'
import { Button } from '../design/ui'
import { styles } from '../design/styles'
import { css } from '../../styled-system/css'
import { decodeJson } from '../lib/input-hints'

const defaults = ['content-type', 'x-kasuri-event-id']
const httpMethods = ['GET', 'POST', 'PUT', 'PATCH', 'DELETE']
const originPattern = /^https:\/\/[a-z0-9.-]+(:\d+)?$|^http:\/\/(localhost|127\.0\.0\.1)(:\d+)?$/
const validName = /^[a-z0-9_-]{1,64}$/i
const authenticationOptions = [
  ['none', 'Public · no authentication'], ['bearer', 'Bearer token'],
  ['query', 'Token in a query parameter'], ['hmac_sha256', 'HMAC signature'],
  ['hmac', 'HMAC signature with event ID (legacy)']
]

function CapturedNames({ label, singular, value, onChange, headers = false }: {
  label: string
  singular: string
  value: Json | undefined
  onChange: (names: string[]) => void
  headers?: boolean
}) {
  const [draft, setDraft] = useState('')
  const parsed = value === undefined ? (headers ? defaults : []) : decodeJson(value)
  const names = Array.isArray(parsed) ? parsed.filter((name): name is string => typeof name === 'string') : []
  const name = headers ? draft.trim().toLowerCase() : draft.trim()
  const duplicate = names.some(existing => (headers ? existing.toLowerCase() : existing) === name)
  const canAdd = validName.test(name) && !duplicate && names.length < 32
  function add() {
    if (!canAdd) return
    onChange([...names, name])
    setDraft('')
  }

  return <fieldset className={styles.conditionRow}>
    <legend>{label}</legend>
    {value !== undefined && (!Array.isArray(parsed) || names.length !== parsed.length) && (
      <p role="alert">The saved list is invalid. Add a name to replace it.</p>
    )}
    {!names.length && <p>None selected.</p>}
    {names.map((entry, index) => <div className={styles.metadataRow} key={index}>
      <code>{entry}</code>
      <Button type="button" visual="ghost" aria-label={`Remove ${entry}`}
        onClick={() => onChange(names.filter((_, position) => position !== index))}>Remove</Button>
    </div>)}
    <label>{singular} name
      <input maxLength={64} value={draft} placeholder={headers ? 'idempotency-key' : 'topic'}
        onChange={event => setDraft(event.target.value)} onKeyDown={event => {
          if (event.key === 'Enter') { event.preventDefault(); add() }
        }} />
    </label>
    {name && !validName.test(name) && <p>Use letters, numbers, hyphens or underscores.</p>}
    {duplicate && <p>Already selected.</p>}
    <Button type="button" disabled={!canAdd} onClick={add}>Add {singular.toLowerCase()}</Button>
  </fieldset>
}

function AllowedOrigins({ value, onChange }: { value: Json | undefined, onChange: (origins: string[] | undefined) => void }) {
  const [draft, setDraft] = useState('')
  const origins = Array.isArray(value) ? value.filter((o): o is string => typeof o === 'string') : []
  const candidate = draft.trim().toLowerCase()
  const wildcard = origins.includes('*')
  const canAdd = !wildcard && origins.length < 16 && !origins.includes(candidate) &&
    (candidate === '*' ? origins.length === 0 : originPattern.test(candidate))
  function add() {
    if (!canAdd) return
    onChange([...origins, candidate])
    setDraft('')
  }
  return <fieldset className={styles.conditionRow}>
    <legend>Browser origins</legend>
    <p>Websites allowed to call this webhook from a browser. Servers can call it either way.</p>
    {!origins.length && <p>None: browsers can't read responses.</p>}
    {origins.map(origin => <div className={styles.metadataRow} key={origin}>
      <code>{origin === '*' ? '* (any website)' : origin}</code>
      <Button type="button" visual="ghost" aria-label={`Remove ${origin}`} onClick={() => {
        const next = origins.filter(o => o !== origin)
        onChange(next.length ? next : undefined)
      }}>Remove</Button>
    </div>)}
    {!wildcard && <label>Origin
      <input maxLength={200} value={draft} placeholder="https://app.example.com"
        onChange={event => setDraft(event.target.value)} onKeyDown={event => {
          if (event.key === 'Enter') { event.preventDefault(); add() }
        }} />
    </label>}
    {candidate && !canAdd && !wildcard && <p>Use an origin like https://app.example.com (no path), or * on its own.</p>}
    {!wildcard && <Button type="button" disabled={!canAdd} onClick={add}>Add origin</Button>}
  </fieldset>
}

export function WebhookBuilder({ config, onChange }: {
  config: Record<string, Json>
  onChange: (config: Record<string, Json>) => void
}) {
  const auth = typeof config.authentication === 'string' ? config.authentication : 'bearer'
  return <section className={styles.conditionBuilder}>
    <label>Authentication<select value={auth} onChange={event => onChange({ ...config, authentication: event.target.value })}>
      {!authenticationOptions.some(([mode]) => mode === auth) && <option value={auth}>Unsupported: {auth}</option>}
      {authenticationOptions.map(([mode, label]) => <option key={mode} value={mode}>{label}</option>)}
    </select></label>
    {auth === 'query' && <label>Token query parameter<input maxLength={64} placeholder="key"
      value={typeof config.queryParameter === 'string' ? config.queryParameter : ''}
      onChange={event => {
        const next = { ...config }
        if (event.target.value) next.queryParameter = event.target.value
        else delete next.queryParameter
        onChange(next)
      }} /></label>}
    {(auth === 'hmac' || auth === 'hmac_sha256') && <label>Signing secret name
      <input value={typeof config.signingSecret === 'string' ? config.signingSecret : ''}
        placeholder="incoming_webhook_key" onChange={event => onChange({ ...config, signingSecret: event.target.value })} />
      <small>Use the name configured in the Worker’s HTTP_SECRETS setting.</small>
    </label>}
    <fieldset className={styles.conditionRow}>
      <legend>Accepted methods</legend>
      <div className={css({ display: 'flex', flexDirection: 'row', flexWrap: 'wrap', gap: '16px' })}>
      {httpMethods.map(method => {
        const selected = Array.isArray(config.methods) ? config.methods : ['POST']
        const checked = selected.includes(method)
        return <label key={method} className={css({ display: 'flex', flexDirection: 'row', alignItems: 'center', gap: '6px' })}>
          <input type="checkbox" className={css({ width: '16px', height: '16px', flexShrink: 0 })} checked={checked} disabled={checked && selected.length === 1}
            onChange={() => {
              const next = httpMethods.filter(m => m === method ? !checked : selected.includes(m))
              const updated = { ...config }
              if (next.length === 1 && next[0] === 'POST') delete updated.methods
              else updated.methods = next
              onChange(updated)
            }} />{method}
        </label>
      })}
      </div>
      <small>GET and DELETE requests start the run with no input; read the query through a Request Context node.</small>
    </fieldset>
    <details open={config.corsOrigins !== undefined || undefined}>
      <summary>Browser access (CORS)</summary>
      <AllowedOrigins value={config.corsOrigins} onChange={corsOrigins => {
        const next = { ...config }
        if (corsOrigins) next.corsOrigins = corsOrigins
        else delete next.corsOrigins
        onChange(next)
      }} />
    </details>
    <details open={config.contextHeaders !== undefined || config.contextQuery !== undefined || undefined}>
      <summary>Request headers and query parameters</summary>
      <div className={styles.conditionBuilder}>
        <p>Use a Request Context node to read these values. Authentication credentials are excluded.</p>
        <CapturedNames label="Recorded headers" singular="Header" headers value={config.contextHeaders}
          onChange={contextHeaders => onChange({ ...config, contextHeaders })} />
        <CapturedNames label="Recorded query parameters" singular="Query parameter" value={config.contextQuery}
          onChange={contextQuery => onChange({ ...config, contextQuery })} />
      </div>
    </details>
  </section>
}
