<script setup lang="ts">
import { computed } from 'vue'
import type { Outcome } from '../contract'
import { renderMarkdown } from '../markdown'
import type { Row } from '../thread'
import ApprovalCard from './ApprovalCard.vue'
import QuestionCard from './QuestionCard.vue'

const props = defineProps<{ row: Row }>()

const OUTCOMES: Record<Outcome, string> = {
  completed: 'Done',
  interrupted: 'Stopped',
  failed: 'Failed',
  declined: 'Declined',
}

const html = computed(() =>
  props.row.type === 'item' && props.row.kind === 'message' ? renderMarkdown(props.row.body) : '',
)
</script>

<template>
  <ApprovalCard v-if="row.type === 'approval'" :row="row" />
  <QuestionCard v-else-if="row.type === 'question'" :row="row" />

  <article v-else-if="row.type === 'user'" class="self-end rounded-lg bg-surface px-4 py-2" aria-label="You">
    <p class="whitespace-pre-wrap [overflow-wrap:anywhere]">{{ row.text }}</p>
  </article>

  <p v-else-if="row.type === 'notice'" class="text-sm text-fg-muted">{{ row.text }}</p>
  <p v-else-if="row.type === 'problem'" class="text-sm text-error [overflow-wrap:anywhere]">{{ row.text }}</p>

  <article v-else-if="row.type === 'item' && row.kind === 'message'" v-show="row.body" class="reply" aria-label="Claude" v-html="html" />

  <details v-else-if="row.type === 'item' && row.kind === 'reasoning'" v-show="row.body" class="text-sm text-fg-muted">
    <summary class="cursor-pointer">Thinking</summary>
    <p class="mt-2 whitespace-pre-wrap [overflow-wrap:anywhere]">{{ row.body }}</p>
  </details>

  <details v-else-if="row.type === 'item'" class="rounded-md border border-border bg-surface text-sm">
    <summary class="flex cursor-pointer items-center gap-3 px-3 py-2">
      <span class="min-w-0 flex-1 truncate font-mono">{{ row.title }}</span>
      <span :class="row.outcome === 'failed' ? 'text-error' : 'text-fg-muted'">
        {{ row.outcome ? OUTCOMES[row.outcome] : 'Running' }}
      </span>
    </summary>
    <div class="flex flex-col gap-2 border-t border-border px-3 py-2">
      <pre v-if="row.input" class="overflow-x-auto whitespace-pre-wrap" aria-label="Input">{{ row.input }}</pre>
      <pre v-if="row.output" class="max-h-80 overflow-auto whitespace-pre-wrap" aria-label="Output">{{ row.output }}</pre>
      <p v-if="row.error" class="text-error">{{ row.error }}</p>
    </div>
  </details>
</template>
