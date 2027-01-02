import { Channel, invoke } from '@tauri-apps/api/core'
import type { ThreadEvent, Verdict } from './contract'

/** Opens the thread and hands every event to `take`. */
export function openThread(take: (event: ThreadEvent) => void): Promise<void> {
  const events = new Channel<ThreadEvent>()
  events.onmessage = take
  return invoke('open_thread', { events })
}

/** Sends the user's message. */
export function sendMessage(text: string): Promise<void> {
  return invoke('send_message', { text })
}

/** Answers an approval. */
export function answerApproval(request: string, verdict: Verdict): Promise<void> {
  return invoke('answer_approval', { request, verdict })
}

/** Answers a question, by question text. */
export function answerQuestion(request: string, answers: Record<string, string>): Promise<void> {
  return invoke('answer_question', { request, answers })
}

/** Stops the running turn. */
export function stopTurn(): Promise<void> {
  return invoke('stop_turn')
}
