import { useCallback, useEffect, useState } from 'react'
import { Copy, RefreshCw } from 'lucide-react'
import { useSettings } from '@/store/settings'
import { useMcp } from '@/store/mcp'
import { api } from '@/lib/api'
import { fieldsForPage } from '@/lib/settingsSchema'
import type { T3Status } from '@/types'
import { FieldControl } from '../FieldControl'
import { Badge, Button, Field, IconButton, Section, TextInput, Toggle, errorMessage, notify } from '../primitives'

/** Settings → MCP → "T3 Code": both directions of the bridge (docs/T3.md).
 *  Caret as a provider inside T3 (`caret acp`, threads then reach T3's desktop/web/iPhone apps), and
 *  Caret delegating out to a T3 server (scoped MCP token + `t3` MCP server preset + thread handoff). */
export function T3Section() {
  const settings = useSettings((s) => s.settings)
  const update = useSettings((s) => s.update)
  const enabled = settings?.t3?.enabled ?? false
  const mcpUrl = settings?.t3?.mcpUrl
  const binaryPath = settings?.t3?.binaryPath
  const [status, setStatus] = useState<T3Status | null>(null)
  const [token, setToken] = useState('')
  const [snippet, setSnippet] = useState<string | null>(null)
  const [busy, setBusy] = useState<string | null>(null)
  const urlField = fieldsForPage('mcp').find((f) => f.id === 't3.mcpUrl')
  const binaryField = fieldsForPage('mcp').find((f) => f.id === 't3.binaryPath')
  const handoffProviderField = fieldsForPage('mcp').find((f) => f.id === 't3.handoffProvider')
  const handoffModelField = fieldsForPage('mcp').find((f) => f.id === 't3.handoffModel')

  const refresh = useCallback(async () => {
    try { setStatus(await api.t3.status()) } catch (e) { notify('error', 'T3 status failed', errorMessage(e)) }
  }, [])
  useEffect(() => { const t = setTimeout(() => void refresh(), 400); return () => clearTimeout(t) }, [refresh, enabled, mcpUrl, binaryPath])

  const copy = async (label: string, text: string) => {
    try { await navigator.clipboard.writeText(text); notify('success', `${label} copied`) } catch (e) { notify('error', 'Copy failed', errorMessage(e)) }
  }
  const saveToken = async () => {
    setBusy('token')
    try { await api.t3.setToken(token); setToken(''); notify('success', 'T3 MCP token stored', 'An existing T3 MCP connection will use the new token.'); void refresh(); void useMcp.getState().load() }
    catch (e) { notify('error', 'Could not store token', errorMessage(e)) } finally { setBusy(null) }
  }
  const connect = async () => {
    const url = (settings?.t3?.mcpUrl ?? '').trim()
    if (!url) { notify('error', 'Set the T3 MCP URL first'); return }
    setBusy('connect')
    try {
      const r = await api.t3.connectMcp(url)
      setSnippet(r.snippet)
      notify('success', 'T3 MCP server added', 'The `t3` server is now in ~/.caret/mcp.json; Caret’s agent can call t3_thread_* tools.')
      void useMcp.getState().load()
    } catch (e) { notify('error', 'Could not connect T3 MCP', errorMessage(e)) } finally { setBusy(null) }
  }

  const tone = !status ? 'default' : status.running ? 'success' : status.installed ? 'warning' : 'default'
  const state = !status ? '…' : status.running ? 't3 server reachable' : status.installed ? 't3 CLI found' : 't3 CLI not found'
  const caretCmd = status?.caretBinary ? `${status.caretBinary} acp` : 'caret acp'
  const registerSnippet = status?.caretBinary ? JSON.stringify({ command: status.caretBinary, args: ['acp'] }, null, 2) : ''

  return (
    <Section title="T3 Code"
      description="Use Caret and T3 Code together (docs/T3.md). Register this Caret binary as a Local ACP command provider inside T3 and Caret’s own agent threads appear in T3’s desktop, web and iPhone apps. Or connect Caret to your T3 server so Caret threads can delegate to, and hand off into, T3 threads."
      actions={<Toggle checked={enabled} onChange={(v) => void update({ t3: { enabled: v } })} label="Enabled" />}>
      <div className="flex flex-wrap items-center gap-2 px-3 py-2 text-xs border-b border-border">
        <Badge tone={tone}>{state}</Badge>
        {status?.binary && <span className="mono text-muted selectable">{status.binary}</span>}
        {status?.hasToken && <Badge>token stored</Badge>}
        <span className="flex-1" />
        <IconButton title="Refresh" onClick={() => void refresh()}><RefreshCw size={12} /></IconButton>
      </div>
      {status?.detail && <div className="px-3 py-1.5 text-[11px] text-faint border-b border-border">{status.detail}</div>}

      <div className="px-3 py-2 border-b border-border">
        <div className="text-xs font-semibold mb-1">Caret as a provider inside T3</div>
        <p className="text-[11px] text-muted mb-2">
          In T3: <b>Settings → Providers → Add provider → Local ACP command</b>, with the command and arguments below.
          Then pick <b>Caret</b> when starting a thread — it runs with your Caret models, tools and sandbox on this
          machine, and the thread is controllable from T3’s desktop, web and iPhone apps. Verify anytime with
          <code className="mono"> {caretCmd} --check</code>.
        </p>
        <div className="flex items-center gap-2 mb-1">
          <code className="mono text-[11px] truncate flex-1 min-w-0 selectable">{caretCmd}</code>
          <Button size="sm" onClick={() => void copy('Caret ACP command', caretCmd)}><Copy size={11} /> Copy</Button>
        </div>
        {registerSnippet && <pre className="mono text-[11px] whitespace-pre-wrap break-all bg-input rounded border border-border p-2 selectable">{registerSnippet}</pre>}
      </div>

      <div className="px-3 py-2">
        <div className="text-xs font-semibold mb-1">Delegate to T3 from Caret</div>
        <p className="text-[11px] text-muted mb-2">
          Create a scoped token on the T3 host (<code className="mono">t3 auth session issue --scope orchestration:write</code>),
          paste it here, set the MCP URL from T3’s <b>Settings → Sharing &amp; access → MCP URL</b>, then Connect.
          Thread row menus also offer <b>Continue in T3 Code</b> to hand a thread off.
        </p>
        {urlField && <FieldControl field={urlField} />}
        {binaryField && <FieldControl field={binaryField} />}
        {handoffProviderField && <FieldControl field={handoffProviderField} />}
        {handoffModelField && <FieldControl field={handoffModelField} />}
        <Field label="Scoped MCP token" hint={status?.hasToken ? 'A token is stored. Enter a new one to replace it.' : undefined}>
          <div className="flex items-center gap-2">
            <TextInput mono type="password" value={token} onChange={setToken} placeholder="Paste the scoped token from the T3 host" />
            <Button size="sm" loading={busy === 'token'} disabled={!token.trim()} onClick={() => void saveToken()}>Store token</Button>
          </div>
        </Field>
        <div className="flex items-center gap-2 mt-2">
          <Button variant="primary" size="sm" loading={busy === 'connect'} onClick={() => void connect()}>Connect MCP server</Button>
          <span className="text-[10px] text-muted">Writes the <code className="mono">t3</code> entry into <code className="mono">~/.caret/mcp.json</code></span>
        </div>
        {snippet && <pre className="mono text-[11px] whitespace-pre-wrap break-all bg-input rounded border border-border p-2 mt-2 selectable">{snippet}</pre>}
      </div>
    </Section>
  )
}
