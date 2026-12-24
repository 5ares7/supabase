import { javascript } from '@codemirror/lang-javascript'
import { PostgreSQL, sql } from '@codemirror/lang-sql'
import { HighlightStyle, syntaxHighlighting } from '@codemirror/language'
import { Compartment, EditorState, Prec } from '@codemirror/state'
import { EditorView, keymap } from '@codemirror/view'
import { tags } from '@lezer/highlight'
import { basicSetup } from 'codemirror'
import { useEffect, useRef } from 'react'

const theme = EditorView.theme({
  '&': { height: '100%', backgroundColor: 'var(--papel)', color: 'var(--tinta)', fontSize: '13.5px' },
  '.cm-content, .cm-gutters': { fontFamily: 'var(--fija)' },
  '.cm-gutters': { backgroundColor: 'var(--papel)', color: 'var(--tenue)', border: 'none' },
  '.cm-activeLine, .cm-activeLineGutter': { backgroundColor: 'var(--roce)' },
  '&.cm-focused': { outline: 'none' },
  '.cm-cursor': { borderLeftColor: 'var(--oro)', borderLeftWidth: '2px' },
  '&.cm-focused > .cm-scroller > .cm-selectionLayer .cm-selectionBackground, .cm-selectionBackground': { backgroundColor: 'var(--marca)' },
  '.cm-tooltip': { backgroundColor: 'var(--papel)', border: '1px solid var(--linea)' },
  '.cm-tooltip-autocomplete ul li[aria-selected]': { backgroundColor: 'var(--teal)', color: '#fff' },
})
const colors = HighlightStyle.define([
  { tag: [tags.keyword, tags.operatorKeyword], color: 'var(--codigo-clave)', fontWeight: '600' },
  { tag: [tags.string, tags.special(tags.string)], color: 'var(--codigo-texto)' },
  { tag: [tags.number, tags.bool, tags.null], color: 'var(--codigo-numero)' },
  { tag: tags.comment, color: 'var(--tenue)', fontStyle: 'italic' },
  { tag: [tags.typeName, tags.function(tags.variableName)], color: 'var(--codigo-tipo)' },
])

export function Editor(props: {
  value: string
  onChange: (value: string) => void
  language: 'sql' | 'typescript'
  label: string
  /** Ctrl+Enter, with the selected text when there is one. */
  onRun?: (selection: string) => void
  /** Tables and columns for completion. */
  schema?: Record<string, string[]>
}) {
  const host = useRef<HTMLDivElement>(null)
  const view = useRef<EditorView>(null)
  const language = useRef(new Compartment())
  const latest = useRef(props)
  latest.current = props
  const extension = () =>
    latest.current.language === 'sql'
      ? sql({ dialect: PostgreSQL, schema: latest.current.schema, upperCaseKeywords: false })
      : javascript({ typescript: true })

  useEffect(() => {
    const editor = new EditorView({
      parent: host.current!,
      state: EditorState.create({
        doc: latest.current.value,
        extensions: [
          Prec.highest(
            keymap.of([
              {
                key: 'Mod-Enter',
                run: ({ state }) => {
                  latest.current.onRun?.(state.sliceDoc(state.selection.main.from, state.selection.main.to))
                  return latest.current.onRun !== undefined
                },
              },
            ]),
          ),
          basicSetup,
          language.current.of(extension()),
          theme,
          syntaxHighlighting(colors),
          EditorView.lineWrapping,
          EditorView.contentAttributes.of({ 'aria-label': latest.current.label }),
          EditorView.updateListener.of((update) => {
            if (update.docChanged) latest.current.onChange(update.state.doc.toString())
          }),
        ],
      }),
    })
    view.current = editor
    return () => editor.destroy()
  }, [])

  useEffect(() => {
    const editor = view.current
    if (editor && editor.state.doc.toString() !== props.value) {
      editor.dispatch({ changes: { from: 0, to: editor.state.doc.length, insert: props.value } })
    }
  }, [props.value])
  useEffect(() => {
    view.current?.dispatch({ effects: language.current.reconfigure(extension()) })
  }, [props.schema, props.language])

  return <div ref={host} className="editor" />
}
