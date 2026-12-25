import { useEffect, useState } from 'react'
import type { Json } from '../../../../packages/contracts/src/index'
import { styles } from '../design/styles'
import { css } from '../../styled-system/css'
import { api } from '../lib/api'
import type { McpClientConnection } from '../lib/api'
import { BoundValue, isBinding, newBinding } from './ExpressionBuilder'

type Props = {
  config: Record<string, Json>
  onChange: (config: Record<string, Json>) => void
}
type Tool = { connection: string, tool: string }
const string = (value: Json | undefined) => typeof value === 'string' ? value : ''
const tools = (value: Json | undefined): Tool[] => Array.isArray(value)
  ? value.flatMap(item => item && typeof item === 'object' && !Array.isArray(item)
    && typeof item.connection === 'string' && typeof item.tool === 'string'
    ? [{ connection: item.connection, tool: item.tool }] : [])
  : []
const pretty = (value: Json | undefined) => value === undefined ? '' : JSON.stringify(value, null, 2)

/** Edits a JSON setting as text, keeping the last valid value until the text parses. */
function JsonSetting({ label, value, placeholder, onChange }: {
  label: string, value: Json | undefined, placeholder: string, onChange: (value: Json | undefined) => void
}) {
  const [text, setText] = useState(() => pretty(value))
  const [invalid, setInvalid] = useState(false)
  return <label>{label}
    <textarea rows={5} placeholder={placeholder} value={text} aria-invalid={invalid}
      onChange={event => {
        setText(event.target.value)
        if (!event.target.value.trim()) { setInvalid(false); onChange(undefined); return }
        try { onChange(JSON.parse(event.target.value) as Json); setInvalid(false) } catch { setInvalid(true) }
      }} />
    {invalid && <span role="alert">Enter valid JSON.</span>}
  </label>
}

export function AiAgentBuilder({ config, onChange }: Props) {
  const [connections, setConnections] = useState<McpClientConnection[] | null>(null)
  const [error, setError] = useState('')
  const set = (key: string, value: Json | undefined) => {
    const next = { ...config }
    if (value === undefined || value === '') delete next[key]
    else next[key] = value
    onChange(next)
  }
  const chosen = tools(config.tools)
  const output = config.output === 'json' ? 'json' : 'text'
  const prompt = config.prompt

  useEffect(() => {
    let active = true
    api.mcpClientConnections().then(result => {
      if (active) setConnections(result.connections)
    }).catch(() => {
      if (active) setError('Could not load MCP connections.')
    })
    return () => { active = false }
  }, [])

  const toggle = (connection: string, tool: string, on: boolean) => {
    const rest = chosen.filter(t => !(t.connection === connection && t.tool === tool))
    const next = on ? [...rest, { connection, tool }] : rest
    const updated: Record<string, Json> = { ...config }
    if (next.length) updated.tools = next
    else { delete updated.tools; delete updated.maxToolCalls }
    onChange(updated)
  }
  const offered = (connections ?? []).flatMap(c => c.tools.map(tool => ({ connection: c.alias, tool })))
  const saved = chosen.filter(t => !offered.some(o => o.connection === t.connection && o.tool === t.tool))

  return <section className={styles.conditionBuilder} aria-label="AI Agent settings">
    <p>Calls a model through this deployment’s Cloudflare AI Gateway. Model and tool output are untrusted: check them before acting.</p>
    <label>Model
      <input value={string(config.model)} placeholder="anthropic/claude-sonnet-5-6" maxLength={200}
        onChange={event => set('model', event.target.value.trim())} />
    </label>
    <label>Instructions
      <textarea rows={5} value={string(config.instructions)} placeholder="You answer booking enquiries…"
        onChange={event => set('instructions', event.target.value)} />
    </label>
    <label>Message
      <select value={prompt === undefined ? 'input' : isBinding(prompt) ? 'expression' : 'text'} onChange={event => {
        const source = event.target.value
        const next = { ...config }
        if (source === 'input') delete next.prompt
        else next.prompt = source === 'text' ? '' : newBinding()
        onChange(next)
      }}>
        <option value="input">The node’s input</option>
        <option value="text">Fixed text</option>
        <option value="expression">Expression</option>
      </select>
    </label>
    {prompt !== undefined && !isBinding(prompt) && <textarea aria-label="Message text" rows={4}
      value={typeof prompt === 'string' ? prompt : JSON.stringify(prompt, null, 2)}
      onChange={event => onChange({ ...config, prompt: event.target.value })} />}
    {isBinding(prompt) && <BoundValue label="Message expression" value={prompt} onChange={value => set('prompt', value)} />}
    <label>Output
      <select value={output} onChange={event => {
        const next: Record<string, Json> = { ...config, output: event.target.value }
        if (event.target.value === 'text') { delete next.output; delete next.outputSchema }
        delete next.simulationResponse
        onChange(next)
      }}>
        <option value="text">Text</option>
        <option value="json">JSON</option>
      </select>
    </label>
    {output === 'json' && <JsonSetting label="Output schema (optional)" value={config.outputSchema}
      placeholder='{"type":"object","required":["reply"],"properties":{"reply":{"type":"string"}}}'
      onChange={value => set('outputSchema', value)} />}
    <label>Max output tokens
      <input type="number" min={1} max={8192} value={typeof config.maxTokens === 'number' ? config.maxTokens : ''} placeholder="1024"
        onChange={event => set('maxTokens', event.target.value ? Number(event.target.value) : undefined)} />
    </label>
    <label>Temperature
      <input type="number" min={0} max={2} step={0.1} value={typeof config.temperature === 'number' ? config.temperature : ''} placeholder="Model default"
        onChange={event => set('temperature', event.target.value ? Number(event.target.value) : undefined)} />
    </label>
    <fieldset>
      <legend>Tools</legend>
      {error && <p role="alert">{error}</p>}
      {connections?.length === 0 && <p className={styles.muted}>No MCP connections are configured for this workspace.</p>}
      {[...offered, ...saved].map(t => {
        const key = `${t.connection}:${t.tool}`
        const on = chosen.some(c => c.connection === t.connection && c.tool === t.tool)
        return <label key={key} className={css({ display: 'flex', flexDirection: 'row', alignItems: 'center', gap: '8px' })}>
          <input type="checkbox" className={css({ width: '16px', height: '16px', flexShrink: 0 })} checked={on} onChange={event => toggle(t.connection, t.tool, event.target.checked)} />
          {' '}{t.tool} <span className={styles.muted}>· {t.connection}{saved.includes(t) ? ' (unavailable)' : ''}</span>
        </label>
      })}
      {chosen.length > 0 && <label>Max tool calls
        <input type="number" min={1} max={16} value={typeof config.maxToolCalls === 'number' ? config.maxToolCalls : ''} placeholder="8"
          onChange={event => set('maxToolCalls', event.target.value ? Number(event.target.value) : undefined)} />
      </label>}
      {chosen.length > 0 && <p className={styles.muted}>Choose read-only tools. If a run restarts, the agent may call them again.</p>}
    </fieldset>
    <JsonSetting key={output} label="Simulation response" value={config.simulationResponse}
      placeholder={output === 'json' ? '{"json":{"reply":"Hi…"}}' : '{"text":"Hi…"}'}
      onChange={value => set('simulationResponse', value)} />
    <a href="https://github.com/haswalt/kasuri/blob/develop/docs/ai-agent.md" target="_blank" rel="noreferrer">Set up AI Gateway</a>
  </section>
}
