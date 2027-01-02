<script setup lang="ts">
import { Button } from '@nuvek/ui'
import { ref } from 'vue'
import type { RequestResult, Verdict } from '../contract'
import { useThread, type ApprovalRow } from '../thread'

const props = defineProps<{ row: ApprovalRow }>()
const thread = useThread()
const sent = ref(false)

const RESULTS: Record<RequestResult, string> = {
  allowed: 'Allowed',
  denied: 'Denied',
  answered: 'Answered',
  withdrawn: 'No longer needed',
}

/** Sends the answer once; a failed one can be tried again. */
async function decide(verdict: Verdict): Promise<void> {
  if (sent.value) return
  sent.value = true
  sent.value = await thread.approve(props.row.request, verdict)
}
</script>

<template>
  <section
    class="rounded-lg border border-warning bg-surface px-4 py-3"
    :aria-label="`Permission: ${row.title}`"
    data-testid="approval"
  >
    <h2 class="font-bold">{{ row.title }}</h2>
    <p v-if="row.reason" class="mt-1 text-sm text-fg-muted">{{ row.reason }}</p>
    <pre
      class="mt-2 max-h-96 overflow-auto rounded-md bg-bg-code p-3 text-sm whitespace-pre-wrap [overflow-wrap:anywhere]"
      tabindex="0"
      aria-label="What it wants to do"
      >{{ row.input }}</pre
    >
    <p v-if="row.result" class="mt-3 text-sm text-fg-muted">{{ RESULTS[row.result] }}</p>
    <div v-else class="mt-3 flex gap-3">
      <Button :disabled="sent" @click="decide('allow')">Allow once</Button>
      <Button variant="danger" :disabled="sent" @click="decide('deny')">Deny</Button>
    </div>
  </section>
</template>
