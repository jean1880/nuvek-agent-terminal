<script setup lang="ts">
import { Button } from '@nuvek/ui'
import { computed, ref } from 'vue'
import { useThread } from '../thread'

const thread = useThread()
const draft = ref('')
const sending = ref(false)

const closed = computed(() => thread.ended || thread.replay)
const hint = computed(() => {
  if (thread.replay) return 'A recording takes no messages'
  return thread.ended ? 'This thread has ended' : 'Message Claude'
})

/** Sends the draft, keeping it when it could not be sent. */
async function send(): Promise<void> {
  const text = draft.value
  if (closed.value || sending.value || !text.trim()) return
  sending.value = true
  if (await thread.send(text)) draft.value = ''
  sending.value = false
}

/** Sends on Enter, except while a word is still being composed. */
function pressed(event: KeyboardEvent): void {
  if (event.key !== 'Enter' || event.shiftKey || event.isComposing) return
  event.preventDefault()
  void send()
}
</script>

<template>
  <form class="border-t border-border px-4 py-3" aria-label="Composer" @submit.prevent="send">
    <div class="mx-auto flex max-w-3xl items-end gap-3">
      <textarea
        v-model="draft"
        class="min-h-11 flex-1 resize-y rounded-md border border-border-strong bg-surface px-3 py-2 text-fg placeholder:text-fg-muted disabled:opacity-60"
        rows="2"
        :aria-label="hint"
        :placeholder="hint"
        :disabled="closed"
        @keydown="pressed"
      />
      <Button v-if="thread.running && !thread.replay" variant="danger" @click="thread.stop()">Stop</Button>
      <Button type="submit" :disabled="closed || sending || !draft.trim()">Send</Button>
    </div>
  </form>
</template>
