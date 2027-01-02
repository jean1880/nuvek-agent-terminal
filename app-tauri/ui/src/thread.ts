import { defineStore } from 'pinia'
import { computed, reactive, ref } from 'vue'
import * as backend from './backend'
import type { AskedQuestion, Outcome, RequestResult, RowKind, ThreadEvent, Verdict } from './contract'

/** A row of the agent's own work. */
export interface ItemRow {
  type: 'item'
  key: string
  kind: RowKind
  title: string
  body: string
  input: string
  output: string
  error: string | null
  outcome: Outcome | null
}

/** A request for the user's permission. */
export interface ApprovalRow {
  type: 'approval'
  key: string
  request: string
  title: string
  input: string
  reason: string | null
  result: RequestResult | null
}

/** Questions the agent asks the user. */
export interface QuestionRow {
  type: 'question'
  key: string
  request: string
  questions: AskedQuestion[]
  result: RequestResult | null
}

/** A plain line of text. */
export interface TextRow {
  type: 'user' | 'notice' | 'problem'
  key: string
  text: string
}

export type Row = ItemRow | ApprovalRow | QuestionRow | TextRow

const TURN_ENDS: Record<Outcome, string> = {
  completed: 'The reply is finished.',
  interrupted: 'The turn was stopped.',
  failed: 'The turn failed.',
  declined: 'The turn was declined.',
}

export const useThread = defineStore('thread', () => {
  const rows = ref<Row[]>([])
  const folder = ref('')
  const model = ref<string | null>(null)
  const replay = ref(false)
  const running = ref(false)
  const ended = ref(false)
  const spoken = ref('')
  const urgent = ref('')
  const items = new Map<string, ItemRow>()
  let count = 0

  const waiting = computed(() =>
    rows.value.some((r) => (r.type === 'approval' || r.type === 'question') && r.result === null),
  )

  /** Adds a row and returns its reactive copy. */
  function add<T extends Row>(row: T): T {
    const shown = reactive(row) as T
    rows.value.push(shown)
    return shown
  }

  function key(): string {
    count += 1
    return `row-${count}`
  }

  function say(type: TextRow['type'], text: string): void {
    add({ type, key: key(), text })
  }

  /** Returns an item's row, making one when its start was never told. */
  function item(id: string): ItemRow {
    const known = items.get(id)
    if (known) return known
    const row = add<ItemRow>({
      type: 'item',
      key: key(),
      kind: 'tool',
      title: '',
      body: '',
      input: '',
      output: '',
      error: null,
      outcome: null,
    })
    items.set(id, row)
    return row
  }

  function take(event: ThreadEvent): void {
    switch (event.type) {
      case 'opened':
        folder.value = event.folder
        replay.value = event.replay
        break
      case 'ready':
        model.value = event.model
        break
      case 'user_message':
        say('user', event.text)
        running.value = true
        break
      case 'turn_started':
        running.value = true
        break
      case 'turn_ended':
        running.value = false
        if (event.error) say('problem', event.error)
        spoken.value = TURN_ENDS[event.outcome]
        break
      case 'item_started': {
        const row = item(event.id)
        row.kind = event.kind
        row.title = event.title || row.title
        row.input = event.input ?? row.input
        break
      }
      case 'text': {
        const row = item(event.id)
        row[event.part] = event.replace ? event.text : row[event.part] + event.text
        break
      }
      case 'item_ended': {
        const row = item(event.id)
        row.outcome = event.outcome
        row.output = event.output ?? row.output
        row.error = event.error
        break
      }
      case 'approval_asked': {
        const title = event.title ? `${event.tool}: ${event.title}` : event.tool
        add<ApprovalRow>({
          type: 'approval',
          key: key(),
          request: event.request,
          title,
          input: event.input,
          reason: event.reason,
          result: null,
        })
        urgent.value = `Claude asks for permission: ${title}`
        break
      }
      case 'question_asked':
        add<QuestionRow>({
          type: 'question',
          key: key(),
          request: event.request,
          questions: event.questions,
          result: null,
        })
        urgent.value = `Claude asks: ${event.questions.map((q) => q.question).join(' ')}`
        break
      case 'request_closed':
        for (const row of rows.value) {
          if ((row.type === 'approval' || row.type === 'question') && row.request === event.request) {
            row.result = event.result
          }
        }
        urgent.value = ''
        break
      case 'notice':
        say('notice', event.text)
        break
      case 'problem':
        say('problem', event.text)
        urgent.value = event.text
        break
      case 'ended':
        running.value = false
        ended.value = true
        if (!event.expected) say('problem', 'Claude has stopped.')
        break
    }
  }

  /** Runs a call to the backend, showing why when it fails. */
  async function attempt(call: Promise<void>): Promise<boolean> {
    try {
      await call
      return true
    } catch (why) {
      say('problem', String(why))
      urgent.value = String(why)
      return false
    }
  }

  const open = () => attempt(backend.openThread(take))
  const send = (text: string) => attempt(backend.sendMessage(text))
  const stop = () => attempt(backend.stopTurn())
  const approve = (request: string, verdict: Verdict) => attempt(backend.answerApproval(request, verdict))
  const answer = (request: string, answers: Record<string, string>) =>
    attempt(backend.answerQuestion(request, answers))

  return {
    rows,
    folder,
    model,
    replay,
    running,
    ended,
    spoken,
    urgent,
    waiting,
    take,
    open,
    send,
    stop,
    approve,
    answer,
  }
})
