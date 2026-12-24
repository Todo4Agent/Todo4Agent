import test from 'node:test'
import assert from 'node:assert/strict'

import { parseRoutePath, routePathOf } from '../src/routes.ts'
import {
  buildTaskInput,
  exportFileNameOf,
  isTaskOverdue,
  isoToLocalInput,
  parseImportJson,
  sortTasks,
} from '../src/task-utils.ts'
import { onEnterSubmit } from '../src/ime.ts'

test('parseRoutePath 解析合法页面与分组路径，忽略末尾斜杠', () => {
  assert.deepEqual(parseRoutePath('/'), { view: null, groupId: null })
  assert.deepEqual(parseRoutePath('/archive'), { view: 'archive', groupId: null })
  assert.deepEqual(parseRoutePath('/trash/'), { view: 'trash', groupId: null })
  assert.deepEqual(parseRoutePath('/mcp'), { view: 'mcp', groupId: null })
  assert.deepEqual(parseRoutePath('/prompt'), { view: 'prompt', groupId: null })
  assert.deepEqual(parseRoutePath('/settings'), { view: 'settings', groupId: null })
  assert.deepEqual(parseRoutePath('/group/42'), { view: 'tasks', groupId: 42 })
  assert.deepEqual(parseRoutePath('/group/007/'), { view: 'tasks', groupId: 7 })
})

test('parseRoutePath 拒绝非法或越界路径', () => {
  const invalid = [
    '',
    '/group/',
    '/group',
    '/group/0',
    '/group/-3',
    '/group/abc',
    '/group/0x10',
    '/group/1e2',
    '/group/1.5',
    '/group/9007199254740993',
    '/group/1/extra',
    '/settings/profile',
    '/api/groups',
    '/unknown',
  ]
  for (const p of invalid) {
    assert.deepEqual(parseRoutePath(p), { view: null, groupId: null }, `should reject ${p}`)
  }
})

test('routePathOf 与 parseRoutePath 往返一致', () => {
  for (const view of ['archive', 'trash', 'mcp', 'prompt', 'settings']) {
    const p = routePathOf(view, 5)
    assert.equal(p, `/${view}`)
    assert.deepEqual(parseRoutePath(p), { view, groupId: null })
  }
  assert.equal(routePathOf('tasks', null), '/')
  assert.equal(routePathOf('tasks', 9), '/group/9')
  assert.deepEqual(parseRoutePath(routePathOf('tasks', 9)), { view: 'tasks', groupId: 9 })
})

function task(partial) {
  return {
    id: partial.id,
    group_id: partial.group_id ?? 1,
    title: partial.title ?? '',
    description: partial.description ?? '',
    status: partial.status ?? 'pending',
    due_at: partial.due_at ?? null,
    created_at: '2026-12-01T00:00:00Z',
    updated_at: '2026-12-01T00:00:00Z',
    sort_order: partial.sort_order ?? 0,
    deleted_at: null,
    archived_at: null,
  }
}

test('sortTasks 时间排序将无截止时间排最后且不修改原数组', () => {
  const input = [
    task({ id: 1, due_at: null }),
    task({ id: 2, due_at: '2026-12-20T00:00:00Z' }),
    task({ id: 3, due_at: null }),
    task({ id: 4, due_at: '2026-12-10T00:00:00Z' }),
  ]
  const snapshot = input.map((t) => t.id)
  const out = sortTasks(input, 'time', 'zh-CN')
  assert.deepEqual(out.map((t) => t.id), [4, 2, 1, 3])
  assert.deepEqual(input.map((t) => t.id), snapshot)
  assert.deepEqual(sortTasks(input, null, 'zh-CN').map((t) => t.id), snapshot)
})

test('sortTasks 标题排序按语言排序', () => {
  const input = [task({ id: 1, title: 'banana' }), task({ id: 2, title: 'Apple' }), task({ id: 3, title: 'cherry' })]
  assert.deepEqual(sortTasks(input, 'title', 'en').map((t) => t.id), [2, 1, 3])
})

test('isTaskOverdue 仅未完成且到期时间早于 now 才算逾期', () => {
  const now = Date.parse('2026-12-24T12:00:00Z')
  assert.equal(isTaskOverdue(task({ due_at: '2026-12-24T11:59:59Z' }), now), true)
  assert.equal(isTaskOverdue(task({ due_at: '2026-12-24T12:00:00Z' }), now), false)
  assert.equal(isTaskOverdue(task({ due_at: '2026-12-24T12:00:01Z' }), now), false)
  assert.equal(isTaskOverdue(task({ due_at: '2026-12-01T00:00:00Z', status: 'done' }), now), false)
  assert.equal(isTaskOverdue(task({ due_at: null }), now), false)
  assert.equal(isTaskOverdue(task({ due_at: 'not-a-date' }), now), false)
})

test('isoToLocalInput 与 buildTaskInput 时间互转与清洗', () => {
  const local = isoToLocalInput('2026-12-24T15:30:45Z')
  assert.match(local, /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}$/)
  assert.equal(isoToLocalInput('invalid-date'), '')

  const input = buildTaskInput({ groupId: 3, title: '  写文档  ', description: ' 备注 ', dueLocal: local })
  assert.deepEqual(input, {
    group_id: 3,
    title: '写文档',
    description: '备注',
    due_at: new Date('2026-12-24T15:30:00Z').toISOString(),
  })

  assert.deepEqual(buildTaskInput({ groupId: 3, title: 'A', description: '', dueLocal: '' }), {
    group_id: 3,
    title: 'A',
    description: '',
    due_at: null,
  })
  assert.equal(buildTaskInput({ groupId: null, title: 'A', description: '', dueLocal: '' }), null)
  assert.equal(buildTaskInput({ groupId: 3, title: '   ', description: '', dueLocal: '' }), null)
  assert.equal(buildTaskInput({ groupId: 3, title: 'A', description: '', dueLocal: 'not-a-date' }), null)
})

test('parseImportJson 校验 JSON 格式与 groups 数组', () => {
  const doc = parseImportJson('{"version":1,"groups":[{"name":"A","tasks":[]}]}')
  assert.equal(doc.groups.length, 1)
  // 空分组数组交给后端返回可读错误（import-empty），客户端格式校验通过
  assert.deepEqual(parseImportJson('{"groups":[]}').groups, [])
  for (const bad of ['not json', 'null', '123', '"str"', '[]', '{}', '{"groups":null}', '{"groups":{}}']) {
    assert.throws(() => parseImportJson(bad), undefined, `should throw on ${bad}`)
  }
})

test('exportFileNameOf 本地时间补零格式', () => {
  const d = new Date(2026, 0, 5, 9, 7, 3)
  assert.equal(exportFileNameOf(d), 'todo4agent-export-20260105-090703.json')
})

test('onEnterSubmit 输入法组合期间或 keyCode 229 不触发提交', () => {
  let count = 0
  const submit = () => count++
  onEnterSubmit({ isComposing: false, keyCode: 13 }, submit)
  assert.equal(count, 1)
  onEnterSubmit({ isComposing: true, keyCode: 13 }, submit)
  onEnterSubmit({ isComposing: false, keyCode: 229 }, submit)
  onEnterSubmit({ isComposing: true, keyCode: 229 }, submit)
  assert.equal(count, 1)
})
