<script setup lang="ts">
import { Button } from '@nuvek/ui'
import { computed, reactive, ref } from 'vue'
import { useThread, type QuestionRow } from '../thread'

const props = defineProps<{ row: QuestionRow }>()
const thread = useThread()
const sent = ref(false)
const picked = reactive<string[][]>(props.row.questions.map(() => []))
const typed = reactive<string[]>(props.row.questions.map(() => ''))

/** Returns the answer to a question: what was typed, or else what was picked. */
function answerTo(at: number): string {
  return typed[at]?.trim() || (picked[at] ?? []).join(', ')
}

const complete = computed(() => props.row.questions.every((_, at) => answerTo(at) !== ''))

/** Picks an option, in place of the others unless several may be picked. */
function pick(at: number, label: string, several: boolean): void {
  const now = picked[at] ?? []
  if (!several) picked[at] = [label]
  else picked[at] = now.includes(label) ? now.filter((l) => l !== label) : [...now, label]
}

/** Sends the answers once; a failed send can be tried again. */
async function send(): Promise<void> {
  if (sent.value || !complete.value) return
  sent.value = true
  const answers = Object.fromEntries(props.row.questions.map((q, at) => [q.question, answerTo(at)]))
  sent.value = await thread.answer(props.row.request, answers)
}
</script>

<template>
  <form
    class="flex flex-col gap-4 rounded-lg border border-warning bg-surface px-4 py-3"
    aria-label="Questions from Claude"
    @submit.prevent="send"
  >
    <fieldset v-for="(question, at) in row.questions" :key="at" :disabled="sent || row.result !== null">
      <legend class="font-bold">{{ question.question }}</legend>
      <label v-for="option in question.options" :key="option.label" class="mt-2 flex items-start gap-2">
        <input
          class="mt-1"
          :type="question.multiSelect ? 'checkbox' : 'radio'"
          :name="`${row.key}-${at}`"
          :checked="picked[at]?.includes(option.label)"
          @change="pick(at, option.label, question.multiSelect)"
        />
        <span>
          {{ option.label }}
          <span v-if="option.description" class="block text-sm text-fg-muted">{{ option.description }}</span>
        </span>
      </label>
      <label class="mt-2 block text-sm">
        Another answer
        <input
          v-model="typed[at]"
          type="text"
          class="mt-1 block w-full rounded-md border border-border-strong bg-bg px-3 py-2 text-base"
        />
      </label>
    </fieldset>
    <p v-if="row.result" class="text-sm text-fg-muted">
      {{ row.result === 'answered' ? 'Answered' : 'No longer needed' }}
    </p>
    <Button v-else type="submit" class="self-start" :disabled="sent || !complete">Answer</Button>
  </form>
</template>
