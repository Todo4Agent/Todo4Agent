<script setup lang="ts">
import { ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import type { Group, Task, TaskInput } from '../types'
import { onEnterSubmit } from '../ime'
import { buildTaskInput, isoToLocalInput } from '../task-utils'

const props = defineProps<{
  modelValue: boolean
  task: Task | null
  groups: Group[]
  /** 新建任务时默认选中的分组（当前界面上选中的分组） */
  defaultGroupId: number | null
}>()

const emit = defineEmits<{
  (e: 'update:modelValue', v: boolean): void
  (e: 'save', input: TaskInput): void
}>()

const { t } = useI18n()

const groupId = ref<number | null>(null)
const title = ref('')
const description = ref('')
const dueLocal = ref('')

watch(
  () => props.modelValue,
  (open) => {
    if (!open) return
    const t = props.task
    title.value = t?.title ?? ''
    description.value = t?.description ?? ''
    dueLocal.value = t?.due_at ? isoToLocalInput(t.due_at) : ''
    groupId.value = t?.group_id ?? props.defaultGroupId ?? props.groups[0]?.id ?? null
  },
)

function save() {
  const input = buildTaskInput({
    groupId: groupId.value,
    title: title.value,
    description: description.value,
    dueLocal: dueLocal.value,
  })
  if (!input) return
  emit('save', input)
  emit('update:modelValue', false)
}
</script>

<template>
  <v-dialog
    :model-value="modelValue"
    max-width="560"
    @update:model-value="emit('update:modelValue', $event)"
  >
    <v-card>
      <v-card-title>{{ task ? t('taskDialog.editTitle') : t('taskDialog.createTitle') }}</v-card-title>
      <v-card-text>
        <v-select
          v-model="groupId"
          :items="groups"
          item-title="name"
          item-value="id"
          :label="t('taskDialog.group')"
          :disabled="groups.length === 0"
          class="mb-2"
        />
        <v-text-field v-model="title" :label="t('taskDialog.title')" required autofocus @keydown.enter="onEnterSubmit($event, save)" />
        <v-textarea v-model="description" :label="t('taskDialog.description')" rows="3" auto-grow />
        <v-text-field v-model="dueLocal" :label="t('taskDialog.due')" type="datetime-local" clearable />
      </v-card-text>
      <v-card-actions>
        <v-spacer />
        <v-btn variant="text" @click="emit('update:modelValue', false)">{{ t('common.cancel') }}</v-btn>
        <v-btn color="primary" :disabled="!title.trim() || groupId == null" @click="save">
          {{ t('common.save') }}
        </v-btn>
      </v-card-actions>
    </v-card>
  </v-dialog>
</template>