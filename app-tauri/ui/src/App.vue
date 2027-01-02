<script setup lang="ts">
import { Chip } from '@nuvek/ui'
import { computed, nextTick, onMounted, ref, watch } from 'vue'
import Composer from './components/Composer.vue'
import TranscriptRow from './components/TranscriptRow.vue'
import { useThread } from './thread'

const NEAR_END = 80

const thread = useThread()
const transcript = ref<HTMLElement>()
const follows = ref(true)

const state = computed(() => {
  if (thread.ended) return 'Ended'
  if (thread.waiting) return 'Waiting for you'
  return thread.running ? 'Working' : 'Ready'
})

/** Follows the reply only while the user is at its end. */
function scrolled(): void {
  const box = transcript.value
  if (box) follows.value = box.scrollHeight - box.scrollTop - box.clientHeight < NEAR_END
}

watch(
  () => thread.rows,
  async () => {
    if (!follows.value) return
    await nextTick()
    transcript.value?.scrollTo({ top: transcript.value.scrollHeight })
  },
  { deep: true },
)

onMounted(thread.open)
</script>

<template>
  <div class="flex h-full flex-col bg-bg text-fg">
    <header class="flex flex-wrap items-center gap-3 border-b border-border px-4 py-2">
      <h1 class="font-bold">Claude</h1>
      <span v-if="thread.model" class="text-sm text-fg-muted">{{ thread.model }}</span>
      <span v-if="thread.folder" class="min-w-0 flex-1 truncate text-sm text-fg-muted" :title="thread.folder">
        {{ thread.folder }}
      </span>
      <Chip v-if="thread.replay">Recording</Chip>
      <span class="ml-auto text-sm" data-testid="state">{{ state }}</span>
    </header>

    <main
      ref="transcript"
      class="min-h-0 flex-1 overflow-y-auto px-4 py-4"
      tabindex="0"
      aria-label="Transcript"
      @scroll.passive="scrolled"
    >
      <div class="mx-auto flex max-w-3xl flex-col gap-4">
        <p v-if="thread.rows.length === 0" class="text-fg-muted">Send a message to start.</p>
        <TranscriptRow v-for="row in thread.rows" :key="row.key" :row="row" />
      </div>
    </main>

    <Composer />

    <p class="sr-only" role="status" data-testid="spoken">{{ thread.spoken }}</p>
    <p class="sr-only" role="alert" data-testid="urgent">{{ thread.urgent }}</p>
  </div>
</template>
