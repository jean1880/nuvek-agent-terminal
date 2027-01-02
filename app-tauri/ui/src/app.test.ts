import { flushPromises, mount, type VueWrapper } from '@vue/test-utils'
import axe from 'axe-core'
import { createPinia, setActivePinia } from 'pinia'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import App from './App.vue'
import type { ThreadEvent } from './contract'
import { renderMarkdown } from './markdown'

const backend = vi.hoisted(() => ({
  openThread: vi.fn(),
  sendMessage: vi.fn(),
  answerApproval: vi.fn(),
  answerQuestion: vi.fn(),
  stopTurn: vi.fn(),
}))
vi.mock('./backend', () => backend)

let app: VueWrapper
let tell: (...events: ThreadEvent[]) => Promise<void>

beforeEach(async () => {
  for (const call of Object.values(backend)) call.mockReset().mockResolvedValue(undefined)
  Element.prototype.scrollTo = vi.fn() as unknown as typeof Element.prototype.scrollTo
  const pinia = createPinia()
  setActivePinia(pinia)
  app = mount(App, { attachTo: document.body, global: { plugins: [pinia] } })
  const take = backend.openThread.mock.calls[0]?.[0] as (event: ThreadEvent) => void
  tell = async (...events) => {
    events.forEach(take)
    await flushPromises()
  }
  await tell({ type: 'opened', folder: '/work/repo', replay: false })
})

afterEach(() => app.unmount())

const approval: ThreadEvent = {
  type: 'approval_asked',
  request: 'r1',
  tool: 'Edit',
  title: 'calc.py',
  input: '{}',
  reason: null,
}

/** Finds a button by its words. */
function button(words: string) {
  const found = app.findAll('button').find((b) => b.text() === words)
  if (!found) throw new Error(`no button ${words}`)
  return found
}

test('a reply streams into one row and its end is spoken', async () => {
  await tell(
    { type: 'user_message', text: 'hello' },
    { type: 'item_started', id: 'm1', kind: 'message', title: '', input: null },
    { type: 'text', id: 'm1', part: 'body', text: 'Some **bo', replace: false },
    { type: 'text', id: 'm1', part: 'body', text: 'ld** text', replace: false },
  )
  expect(app.get('[data-testid=state]').text()).toBe('Working')
  expect(app.findAll('.reply')).toHaveLength(1)
  expect(app.get('.reply strong').text()).toBe('bold')
  await tell({ type: 'turn_ended', outcome: 'completed', error: null })
  expect(app.get('[data-testid=spoken]').text()).toBe('The reply is finished.')
  expect(app.get('[data-testid=state]').text()).toBe('Ready')
})

test('an approval is announced, answered once and closed', async () => {
  await tell(approval)
  expect(app.get('[role=alert]').text()).toContain('Edit: calc.py')
  await button('Allow once').trigger('click')
  await button('Allow once').trigger('click')
  expect(backend.answerApproval.mock.calls).toEqual([['r1', 'allow']])
  await tell({ type: 'request_closed', request: 'r1', result: 'allowed' })
  expect(app.get('[data-testid=approval]').text()).toContain('Allowed')
  expect(app.get('[data-testid=approval]').findAll('button')).toHaveLength(0)
})

test('an answer that could not be sent can be tried again', async () => {
  backend.answerApproval.mockRejectedValueOnce('This thread has ended.')
  await tell(approval)
  await button('Deny').trigger('click')
  await flushPromises()
  expect(app.text()).toContain('This thread has ended.')
  await button('Deny').trigger('click')
  expect(backend.answerApproval).toHaveBeenCalledTimes(2)
})

test('a question is answered by its text', async () => {
  const options = ['Red', 'Blue'].map((label) => ({ label, description: null }))
  await tell({
    type: 'question_asked',
    request: 'q1',
    questions: [{ header: 'Colour', question: 'Which colour?', options, multiSelect: false }],
  })
  await app.findAll('input[type=radio]')[1]?.trigger('change')
  await app.get('form[aria-label="Questions from Claude"]').trigger('submit')
  expect(backend.answerQuestion).toHaveBeenCalledWith('q1', { 'Which colour?': 'Blue' })
})

test('a message that could not be sent stays in the composer', async () => {
  backend.sendMessage.mockRejectedValueOnce('This thread has ended.')
  const box = app.get<HTMLTextAreaElement>('textarea')
  await box.setValue('keep me')
  await box.trigger('keydown', { key: 'Enter' })
  await flushPromises()
  expect(box.element.value).toBe('keep me')
  await box.trigger('keydown', { key: 'Enter' })
  await flushPromises()
  expect(box.element.value).toBe('')
})

test('nothing in a reply can be followed, loaded or run', () => {
  const html = renderMarkdown(
    '[here](https://example.com/a) ![x](https://example.com/b.png) <img src=x onerror=alert(1)> [j](javascript:alert(1))',
  )
  const box = document.createElement('div')
  box.innerHTML = html
  expect(box.querySelector('a, img, script, [onerror]')).toBeNull()
  expect(box.textContent).toContain('here (https://example.com/a)')
})

test('the window has no accessibility faults', async () => {
  await tell(
    { type: 'user_message', text: 'hello' },
    { type: 'item_started', id: 'm1', kind: 'message', title: '', input: null },
    { type: 'text', id: 'm1', part: 'body', text: 'A reply', replace: false },
    { type: 'item_started', id: 't1', kind: 'tool', title: 'ls', input: '{}' },
    approval,
  )
  const found = await axe.run(document.body, { rules: { 'color-contrast': { enabled: false } } })
  expect(found.violations.map((v) => `${v.id}: ${v.nodes.map((n) => n.html).join()}`)).toEqual([])
})
