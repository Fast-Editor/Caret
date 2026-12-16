import { describe, it, expect } from 'vitest'
import { resolvePathRef, type PathRefIo } from './resolvePathRef'

const ROOT = '/ws'
function io(existing: string[], quick: Array<{ relPath: string; ignored?: boolean }> = []): PathRefIo {
  return {
    exists: async (p) => existing.includes(p),
    quickOpen: async () => quick.map((q) => ({ path: `${ROOT}/${q.relPath}`, relPath: q.relPath, ignored: q.ignored })),
  }
}

describe('resolvePathRef', () => {
  it('passes absolute paths through untouched', async () => {
    expect(await resolvePathRef('/etc/hosts', ROOT, io([]))).toEqual({ kind: 'found', path: '/etc/hosts' })
  })

  it('uses the root-relative path when it exists', async () => {
    expect(await resolvePathRef('src/a.ts', ROOT, io(['/ws/src/a.ts']))).toEqual({ kind: 'found', path: '/ws/src/a.ts' })
  })

  it('falls back to a unique quick-open basename match', async () => {
    const r = await resolvePathRef('fd-stream.ts', ROOT, io([], [{ relPath: 'src/net/fd-stream.ts' }, { relPath: 'src/net/fd-stream.test.ts' }]))
    expect(r).toEqual({ kind: 'found', path: '/ws/src/net/fd-stream.ts' })
  })

  it('matches multi-segment refs by path suffix', async () => {
    const r = await resolvePathRef('net/fd-stream.ts', ROOT, io([], [{ relPath: 'src/net/fd-stream.ts' }, { relPath: 'src/other/fd-stream.ts' }]))
    expect(r).toEqual({ kind: 'found', path: '/ws/src/net/fd-stream.ts' })
  })

  it('prefers tracked files over ignored ones', async () => {
    const r = await resolvePathRef('index.js', ROOT, io([], [{ relPath: 'node_modules/x/index.js', ignored: true }, { relPath: 'lib/index.js' }]))
    expect(r).toEqual({ kind: 'found', path: '/ws/lib/index.js' })
  })

  it('reports ambiguity when several tracked files share the suffix', async () => {
    const r = await resolvePathRef('index.ts', ROOT, io([], [{ relPath: 'a/index.ts' }, { relPath: 'b/index.ts' }]))
    expect(r).toEqual({ kind: 'ambiguous', candidates: ['/ws/a/index.ts', '/ws/b/index.ts'] })
  })

  it('does not accept fuzzy matches that only share characters', async () => {
    const r = await resolvePathRef('fd-stream.ts', ROOT, io([], [{ relPath: 'src/fdstream.ts' }, { relPath: 'src/fd-streams.ts' }]))
    expect(r).toEqual({ kind: 'missing', tried: '/ws/fd-stream.ts' })
  })

  it('reports missing when quick-open throws', async () => {
    const r = await resolvePathRef('x.ts', ROOT, { exists: async () => false, quickOpen: async () => { throw new Error('no index') } })
    expect(r).toEqual({ kind: 'missing', tried: '/ws/x.ts' })
  })

  it('reports missing without a workspace root', async () => {
    expect(await resolvePathRef('x.ts', null, io([]))).toEqual({ kind: 'missing', tried: 'x.ts' })
  })
})
