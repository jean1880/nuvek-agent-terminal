import DOMPurify from 'dompurify'
import MarkdownIt from 'markdown-it'

const markdown = new MarkdownIt({ html: false, linkify: false, typographer: false })
const escape = markdown.utils.escapeHtml

markdown.renderer.rules.link_open = () => '<span class="underline">'
markdown.renderer.rules.link_close = (tokens, at) => {
  let open = at - 1
  while (open > 0 && tokens[open]?.type !== 'link_open') open -= 1
  return `</span> (${escape(String(tokens[open]?.attrGet('href') ?? ''))})`
}
markdown.renderer.rules.image = (tokens, at) => escape(`[image: ${tokens[at]?.content ?? ''}]`)

/** Turns an agent's Markdown into safe HTML in which nothing can be followed or loaded. */
export function renderMarkdown(source: string): string {
  return DOMPurify.sanitize(markdown.render(source), {
    FORBID_TAGS: ['a', 'img', 'form', 'input', 'button', 'style', 'svg', 'math'],
    FORBID_ATTR: ['style', 'id', 'name'],
  })
}
