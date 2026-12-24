export type ViewName = 'tasks' | 'settings' | 'mcp' | 'prompt' | 'archive' | 'trash'

/** 从路径解析视图与分组：/group/{id}、/archive、/trash、/mcp、/prompt、/settings */
export function parseRoutePath(pathname: string): { view: ViewName | null; groupId: number | null } {
  const seg = pathname.replace(/\/+$/, '').split('/').filter(Boolean)
  if (seg.length === 1) {
    const v = seg[0]
    if (v === 'archive' || v === 'trash' || v === 'mcp' || v === 'prompt' || v === 'settings') {
      return { view: v, groupId: null }
    }
  } else if (seg.length === 2 && seg[0] === 'group') {
    if (/^\d+$/.test(seg[1])) {
      const n = Number(seg[1])
      if (Number.isSafeInteger(n) && n > 0) return { view: 'tasks', groupId: n }
    }
  }
  return { view: null, groupId: null }
}

export function routePathOf(view: ViewName, groupId: number | null): string {
  if (view !== 'tasks') return `/${view}`
  return groupId != null ? `/group/${groupId}` : '/'
}
