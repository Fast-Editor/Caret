/**
 * Resolve a path mentioned in chat markdown (e.g. `fd-stream.ts`, `src/a.ts:42`) to a real file.
 *
 * Models frequently cite files by basename or by a path relative to some subfolder, so joining the
 * ref onto the workspace root is only a first guess. When that guess does not exist we fall back to
 * the quick-open index and accept a match whose relative path ends with the cited path. Several
 * candidates with the same suffix means the ref is ambiguous: we return them all so the caller can
 * hand off to the file picker instead of opening the wrong one.
 */
export interface PathRefIo {
  exists: (path: string) => Promise<boolean>
  quickOpen: (query: string, limit?: number) => Promise<Array<{ path: string; relPath: string; ignored?: boolean }>>
}

export type PathRefResolution =
  | { kind: 'found'; path: string }
  | { kind: 'ambiguous'; candidates: string[] }
  | { kind: 'missing'; tried: string }

export async function resolvePathRef(ref: string, root: string | null | undefined, io: PathRefIo): Promise<PathRefResolution> {
  if (ref.startsWith('/')) return { kind: 'found', path: ref }
  const naive = root ? `${root}/${ref}` : ref
  if (await io.exists(naive).catch(() => false)) return { kind: 'found', path: naive }
  if (!root) return { kind: 'missing', tried: naive }

  let results: Array<{ path: string; relPath: string; ignored?: boolean }> = []
  try { results = await io.quickOpen(ref, 50) } catch { return { kind: 'missing', tried: naive } }
  const suffix = `/${ref}`
  const exact = results.filter((r) => r.relPath === ref || r.relPath.endsWith(suffix))
  // Prefer tracked files; ignored ones (node_modules, build output) only count when nothing else matches.
  const tracked = exact.filter((r) => !r.ignored)
  const pool = tracked.length > 0 ? tracked : exact
  const unique = [...new Set(pool.map((r) => r.path))]
  if (unique.length === 1) return { kind: 'found', path: unique[0] }
  if (unique.length > 1) return { kind: 'ambiguous', candidates: unique }
  return { kind: 'missing', tried: naive }
}
