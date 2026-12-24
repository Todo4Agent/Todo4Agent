import type { ExportDoc, Task, TaskInput } from './types'

export type TaskSortMode = 'time' | 'title'

/** 按排序模式返回新数组（不修改原数组）；默认顺序保持输入顺序，截止时间模式无截止排最后 */
export function sortTasks(tasks: readonly Task[], mode: TaskSortMode | null, locale: string): Task[] {
  const list = [...tasks]
  if (mode === 'time') {
    list.sort((a, b) => {
      if (a.due_at == null && b.due_at == null) return 0
      if (a.due_at == null) return 1
      if (b.due_at == null) return -1
      return a.due_at.localeCompare(b.due_at)
    })
  } else if (mode === 'title') {
    list.sort((a, b) => a.title.localeCompare(b.title, locale))
  }
  return list
}

/** 未完成且已过期（截止时间与 now 不可解析时不算过期） */
export function isTaskOverdue(task: Pick<Task, 'due_at' | 'status'>, now = Date.now()): boolean {
  if (!task.due_at || task.status === 'done') return false
  const d = new Date(task.due_at)
  return !isNaN(d.getTime()) && d.getTime() < now
}

/** ISO 时间 → 本地 datetime-local 输入值；非法时间返回空串 */
export function isoToLocalInput(iso: string): string {
  const d = new Date(iso)
  if (isNaN(d.getTime())) return ''
  const pad = (n: number) => String(n).padStart(2, '0')
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(d.getHours())}:${pad(d.getMinutes())}`
}

/** 由表单字段构造保存输入；分组为空、标题空白或本地时间非法时返回 null（不提交） */
export function buildTaskInput(opts: {
  groupId: number | null
  title: string
  description: string
  dueLocal: string
}): TaskInput | null {
  const { groupId, title, description, dueLocal } = opts
  if (groupId == null || !title.trim()) return null
  let due_at: string | null = null
  if (dueLocal) {
    const d = new Date(dueLocal)
    if (isNaN(d.getTime())) return null
    due_at = d.toISOString()
  }
  return {
    group_id: groupId,
    title: title.trim(),
    description: description.trim(),
    due_at,
  }
}

/** 解析界面选择的导入 JSON 文本：非法 JSON 或缺少 groups 数组时抛错 */
export function parseImportJson(text: string): ExportDoc {
  const doc: unknown = JSON.parse(text)
  if (doc == null || typeof doc !== 'object' || !Array.isArray((doc as ExportDoc).groups)) {
    throw new Error('invalid import document')
  }
  return doc as ExportDoc
}

/** 导出文件名（本地时间戳，避免同日多次导出覆盖；与后端下载目录命名一致） */
export function exportFileNameOf(d: Date): string {
  const p = (n: number) => String(n).padStart(2, '0')
  return `todo4agent-export-${d.getFullYear()}${p(d.getMonth() + 1)}${p(d.getDate())}-${p(d.getHours())}${p(d.getMinutes())}${p(d.getSeconds())}.json`
}
