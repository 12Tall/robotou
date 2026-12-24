import { TableKit } from '@tiptap/extension-table';
import { TaskItem, TaskList } from '@tiptap/extension-list';
import { Editor, InputRule, Mark, Node } from '@tiptap/core';
import { StarterKit } from '@tiptap/starter-kit';
import { Markdown } from '@tiptap/markdown';
import { BlockMath, InlineMath, Mathematics } from '@tiptap/extension-mathematics';
import { TextSelection } from '@tiptap/pm/state';
import katex from 'katex';

const KATEX = { output: 'mathml', trust: false, throwOnError: false, maxSize: 8, maxExpand: 400 };
const TEXT = {
  zh: { title: '无标题备忘', body: '写点什么…  支持 Markdown 与 $公式$', save: '保存', saving: '保存中…', dirty: '● 未保存', clean: '✓ 已保存',
    failed: '保存失败', apply: '应用', cancel: '取消', remove: '删除', inline: '行内公式', block: '块级公式', dollar: '公式中不能包含 $',
    unsafe: '含可视模式无法完整保留的语法，已保持源码模式', keys: 'Ctrl+S 保存 · Ctrl+M 源码 · Esc 关闭', source: 'Markdown 源码', field: '输入 LaTeX，例如 \\frac{a}{b}' },
  en: { title: 'Untitled memo', body: 'Write something…  Markdown and $math$ supported', save: 'Save', saving: 'Saving…', dirty: '● Unsaved', clean: '✓ Saved',
    failed: 'Save failed', apply: 'Apply', cancel: 'Cancel', remove: 'Delete', inline: 'Inline formula', block: 'Block formula', dollar: 'A formula cannot contain $',
    unsafe: 'Visual mode cannot fully preserve this syntax; staying in source mode', keys: 'Ctrl+S save · Ctrl+M source · Esc close', source: 'Markdown source', field: 'Enter LaTeX, e.g. \\frac{a}{b}' },
};
const TOOLS = [
  { id: 'undo', glyph: '↶', zh: '撤销 Ctrl+Z', en: 'Undo Ctrl+Z', run: c => c.undo() },
  { id: 'redo', glyph: '↷', zh: '重做 Ctrl+Shift+Z', en: 'Redo Ctrl+Shift+Z', run: c => c.redo() },
  null,
  { id: 'bold', glyph: 'B', zh: '加粗 Ctrl+B', en: 'Bold Ctrl+B', run: c => c.toggleBold(), on: ['bold'] },
  { id: 'italic', glyph: 'I', zh: '斜体 Ctrl+I', en: 'Italic Ctrl+I', run: c => c.toggleItalic(), on: ['italic'] },
  { id: 'code', glyph: '`c`', zh: '行内代码 Ctrl+E', en: 'Inline code Ctrl+E', run: c => c.toggleCode(), on: ['code'] },
  null,
  ...[1, 2, 3].map(level => ({ id: `h${level}`, glyph: `H${level}`, zh: `${level} 级标题`, en: `Heading ${level}`,
    run: c => c.toggleHeading({ level }), on: ['heading', { level }] })),
  null,
  { id: 'bullet', glyph: '•≡', zh: '无序列表', en: 'Bullet list', run: c => c.toggleBulletList(), on: ['bulletList'] },
  { id: 'ordered', glyph: '1≡', zh: '有序列表', en: 'Ordered list', run: c => c.toggleOrderedList(), on: ['orderedList'] },
  { id: 'codeblock', glyph: '{ }', zh: '代码块', en: 'Code block', run: c => c.toggleCodeBlock(), on: ['codeBlock'] },
  null,
  { id: 'math-inline', glyph: '$x$', zh: '行内公式', en: 'Inline formula', math: 'inline' },
  { id: 'math-block', glyph: '$$', zh: '块级公式', en: 'Block formula', math: 'block' },
  null,
  { id: 'image', glyph: '▧', zh: '插入图片', en: 'Insert image' },
  { id: 'file', glyph: '↗', zh: '插入文件引用', en: 'Insert file reference' },
  { id: 'source', glyph: 'MD', zh: '切换源码 Ctrl+M', en: 'Toggle source Ctrl+M' },
];
const CSS = `
:root{color-scheme:dark;--bg:#10161f;--panel:#1b2736;--line:#2a394a;--text:#dbe6f3;--dim:#a5b8ce;--accent:#7de2ca;--bad:#ff9a8f}
*{box-sizing:border-box}[hidden]{display:none!important}html,body{height:100%;margin:0}
body{display:flex;flex-direction:column;background:var(--bg);color:var(--text);font:14px/1.7 'JetBrains Mono','Noto Sans Mono CJK SC',ui-monospace,monospace}
button,input,textarea{font:inherit;color:inherit}
button{border:1px solid transparent;border-radius:4px;background:none;padding:2px 8px;cursor:pointer;color:var(--dim)}
button:hover:not(:disabled){color:var(--text);background:#223142}button:disabled{opacity:.35;cursor:default}
button:focus-visible{outline:1px solid var(--accent)}button[aria-pressed=true]{color:var(--accent);border-color:#3b6d68;background:#1d3339}
header{display:flex;gap:12px;align-items:center;padding:12px 18px 8px}header::before{content:'▍';color:var(--accent)}
#title{flex:1;min-width:0;border:0;outline:0;background:none;font-size:18px;font-weight:700}::placeholder{color:#95a9c1;opacity:1}
#save,.apply{color:var(--bg)!important;background:var(--accent)!important;font-weight:700;padding:3px 14px}
nav{display:flex;flex-wrap:wrap;gap:2px;align-items:center;padding:5px 14px;background:var(--panel);border-block:1px solid var(--line)}
nav i{width:1px;height:16px;margin:0 6px;background:var(--line)}#bold{font-weight:800}#italic{font-style:italic}#source{margin-left:auto}
.formula{display:grid;grid-template-columns:1fr auto;gap:8px 12px;padding:10px 18px;background:#152030;border-bottom:1px solid var(--line)}
.formula label{color:var(--accent);font-size:12px;grid-column:1/-1}.formula textarea{resize:vertical;min-height:34px;padding:4px 10px;background:var(--bg);border:1px solid var(--line);border-radius:4px;outline:0}
.formula textarea:focus{border-color:var(--accent)}.formula div{display:flex;gap:4px;align-items:start}
.formula output{grid-column:1/-1;min-height:28px;max-height:140px;overflow:auto;white-space:normal}.formula output.bad{color:var(--bad);font-size:12px}
main{flex:1;min-height:0;display:flex}.stage{flex:1;min-width:0;overflow:auto}
.tiptap{min-height:100%;outline:0;caret-color:#86caff;box-sizing:content-box}
.stage.empty .tiptap::before{content:attr(data-placeholder);float:left;height:0;color:#95a9c1;pointer-events:none}
.tiptap li p{margin:.15em 0}
.tiptap img{max-width:100%;max-height:420px}
.tiptap ul[data-type=taskList]{list-style:none;padding-left:6px}
.tiptap li[data-type=taskItem]{display:flex;gap:8px}
dialog{background:var(--panel);color:var(--text);border:1px solid var(--line);border-radius:8px;max-width:90vw}
dialog small{color:var(--dim);padding:0 6px}dialog select{display:block;max-width:70vw;width:100%;background:var(--bg);color:var(--text);margin:6px 0}dialog select[hidden]{display:none}
dialog input{display:block;padding:6px;background:var(--bg);border:1px solid var(--line);width:min(420px,70vw);margin:4px 0 12px}
.lnk{color:#86caff;text-decoration:underline}::selection{background:#77aeff66}
.tiptap-mathematics-render{cursor:pointer;border-radius:4px;padding:0 3px;white-space:normal}.tiptap-mathematics-render:hover,.ProseMirror-selectednode{background:#31516c}
.tiptap [data-type=block-math]{text-align:center;padding:10px;overflow-x:auto}math{font-family:'STIX Two Math','Latin Modern Math','Noto Sans Math',math;font-size:1.15em}annotation{display:none}
#raw{flex:1;border:0;outline:0;resize:none;background:var(--bg);padding:20px 28px;tab-size:4;caret-color:var(--accent)}
footer{display:flex;gap:16px;padding:5px 18px;background:var(--panel);border-top:1px solid var(--line);color:var(--dim);font-size:12px}
footer .note{flex:1;min-width:0;overflow-wrap:anywhere}footer .bad{color:var(--bad)}footer .dirty{color:#f2cc82}`;

const el = (tag, props = {}, ...kids) => { const n = Object.assign(document.createElement(tag), props); n.append(...kids); return n; };
const csp = el('meta', { httpEquiv: 'Content-Security-Policy',
  content: "img-src data:; media-src 'none'; font-src 'none'; connect-src 'none'; frame-src 'none'; object-src 'none'; form-action 'none'; base-uri 'none'" });
document.head.append(csp, el('style', { textContent: CSS }));
const title = el('input', { id: 'title', type: 'text', autocomplete: 'off', spellcheck: false });
const saveButton = el('button', { id: 'save', type: 'button' });
const nav = el('nav');
const label = el('label', { htmlFor: 'formula' });
const field = el('textarea', { id: 'formula', rows: 1, spellcheck: false });
const [applyButton, cancelButton, removeButton] = ['apply', 'cancel', 'remove'].map(className => el('button', { type: 'button', className }));
const preview = el('output');
const panel = el('section', { className: 'formula', hidden: true }, label, field, el('div', {}, applyButton, cancelButton, removeButton), preview);
const stage = el('div', { className: 'stage' });
const area = el('textarea', { id: 'raw', hidden: true, spellcheck: false });
const state = el('span'), notice = el('span', { className: 'note' }), keys = el('span');
notice.setAttribute('role', 'status');
document.body.append(el('header', {}, title, saveButton), nav, panel, el('main', {}, stage, area), el('footer', {}, state, notice, keys));

let T = TEXT.en, zh = false, editor = null, source = false, valid = false, crlf = false, formula = null;
let titleRaw = '', titleBase = '', rawBase = '', baseDoc = null, srcText = '', srcBase = '';
let failedSave = false;
let saved = { title: '', body: '' }, pending = null, again = false;
window.memoDirty = false;

// Links stay in the document model but never become navigable anchors.
const InertLink = Mark.create({
  name: 'link', inclusive: false,
  addAttributes: () => ({ href: { default: '' }, title: { default: null }, auto: { default: false } }),
  parseHTML: () => [],
  renderHTML: ({ mark }) => ['span', { class: 'lnk', title: String(mark.attrs.href) }, 0],
  markdownTokenName: 'link',
  parseMarkdown: (token, h) => h.applyMark('link', h.parseInline(token.tokens || []),
    { href: token.href, title: token.title || null, auto: !String(token.raw).startsWith('[') }),
  renderMarkdown: (node, h) => {
    const { href = '', title: hint, auto } = node.attrs || {}, text = h.renderChildren(node);
    return auto ? text : `[${text}](${href}${hint ? ` "${hint}"` : ''})`;
  },
});
// Preserve the Markdown destination verbatim. Never give the editor a file URL.
let images = new Map();
const ImageRef = Node.create({
  name: 'image', inline: true, group: 'inline', atom: true,
  addAttributes: () => ({ src: {default:''}, alt: {default:''}, raw: {default:''} }),
  markdownTokenName: 'image',
  parseMarkdown: token => ({ type:'image', attrs:{src:token.href, alt:token.text, raw:token.raw} }),
  renderMarkdown: node => node.attrs.raw,
  renderHTML: ({node}) => {
    const {alt} = node.attrs;
    const src = images.get(node.attrs.src) || node.attrs.src;
    return /^data:image\/(png|jpeg|gif|webp);base64,/i.test(src)
      ? ['img', {src, alt}]
      : ['span',{class:'lnk',title:src},'▧ ' + (alt || src)];
  },
  addNodeView: () => ({node}) => {
    const dom = el('span');
    imageViews.set(dom, node.attrs); paintImage(dom, node.attrs);
    return { dom, ignoreMutation: m => m.type !== 'selection', destroy: () => imageViews.delete(dom) };
  },
});
// Repaint image views only: no transaction, undo step or Markdown change.
const imageViews = new Map(), asked = new Set();
let asking = null, inserted = '';
function paintImage(dom, {src, alt}) {
  const data = images.get(src) || src;
  dom.replaceChildren(/^data:image\/(png|jpeg|gif|webp);base64,/i.test(data)
    ? el('img', {src:data, alt})
    : el('span', {className:'lnk', title:src, textContent:'▧ ' + (alt || src)}));
}
function requestImages() {
  if (!editor || source || asking || asked.size >= 128) return;
  const want = new Set();
  editor.state.doc.descendants(node => {
    const src = node.type.name === 'image' ? node.attrs.src : '';
    if (src && want.size < 16 && src.length <= 2048 && !/^(data|https?):/i.test(src)
      && !images.has(src) && !asked.has(src)) want.add(src);
  });
  if (!want.size) return;
  asking = [...want]; asking.forEach(src => asked.add(src));
  window.ipc.postMessage(JSON.stringify({images:asking}));
}
window.memoImages = found => {
  const sent = asking || []; asking = null;
  for (const src of sent) if (Object.hasOwn(found, src)) images.set(src, found[src]);
  for (const [dom, attrs] of imageViews) if (sent.includes(attrs.src)) paintImage(dom, attrs);
  if (sent.includes(inserted)) {
    if (!images.has(inserted)) note(zh ? '图片无法显示：须在当前工作区内，PNG/JPEG/GIF/WebP，不超过 2 MiB'
      : 'Image unavailable: use a workspace PNG/JPEG/GIF/WebP up to 2 MiB', true);
    inserted = '';
  }
  if(waitingToSave){waitingToSave=false;sendPending();}
  requestImages();
};

function insertReference(md) {
  if (source) {
    area.setRangeText(md, area.selectionStart, area.selectionEnd, 'end');
    area.focus(); refresh();
  } else {
    const parsed = editor.markdown.parse(md);
    const first = parsed.content?.[0];
    const content = first?.type === 'image' ? [first] : first?.content;
    if (!content || !faithful(md, editor.markdown.serialize(parsed))) {
      note(T.unsafe,true); return;
    }
    const {to, node} = editor.state.selection;
    const chain = editor.chain().focus();
    if(node) chain.setTextSelection(TextSelection.near(editor.state.doc.resolve(to),1).from);
    chain.insertContent(content).command(({tr})=>{
      if(tr.selection.node) tr.setSelection(TextSelection.near(tr.doc.resolve(tr.selection.to),1));
      return true;
    }).run();
  }
}
let canBrowse=false, paths=null, listing=false, showPaths=null;
window.memoPaths = result => {
  paths=Array.isArray(result)?result:[];
  listing=false;
  showPaths?.();
};
function referenceDialog(image) {
  if (!applyFormula()) return;
  const dialog=el('dialog');
  const path=el('input',{required:true,placeholder:image?'images/photo.png':'docs/notes.md'});
  const name=el('input',{placeholder:zh?'默认使用文件名':'Defaults to the filename'});
  const submit=el('button',{className:'apply',type:'submit',textContent:T.apply});
  const cancel=el('button',{type:'button',textContent:T.cancel});
  const form=el('form',{},el('label',{},zh?'工作区路径或网址':'Workspace path or URL',path),
    el('label',{},zh?'显示文字':'Label',name),submit,cancel);
  const browse=el('button',{type:'button',textContent:zh?'选择文件…':'Browse…'});
  const picks=el('select',{size:5,hidden:true});
  picks.setAttribute('aria-label',zh?'文件列表':'Files');
  const summary=el('small',{role:'status'});
  const filter=()=>{
    if(!paths || !dialog.open || picks.hidden)return;
    const term=path.value.toLowerCase();
    const names=paths.filter(p=>(!image||/\.(png|jpe?g|webp|gif)$/i.test(p))&&p.toLowerCase().includes(term)).slice(0,100);
    picks.replaceChildren(...names.map(p=>el('option',{textContent:p,value:p})));
    picks.selectedIndex=-1;
    summary.textContent=names.length?(zh?'输入路径筛选，回车选择':'Filter by path and press Enter to choose'):(zh?'无匹配，请输入路径':'No match. Type a path instead.');
  };
  if(canBrowse){
    form.firstChild.after(browse,summary,picks);
    browse.onclick=()=>{
      picks.hidden=false;showPaths=filter;
      if(paths)filter();
      else if(!listing){listing=true;window.ipc.postMessage(JSON.stringify({browse:{}}));}
      if(listing)summary.textContent=zh?'正在读取…':'Loading…';
      path.focus();
    };
    const choose=()=>{
      if(!picks.value)return;
      if(!name.value)name.value=picks.value.split('/').pop();
      path.value=picks.value.replace(/[%?#]/g,c=>'%'+c.charCodeAt(0).toString(16).toUpperCase());
      path.setCustomValidity('');picks.hidden=true;summary.textContent='';name.focus();
    };
    path.onkeydown=e=>{if(e.key==='ArrowDown'&&!picks.hidden&&picks.options.length){e.preventDefault();picks.focus();picks.selectedIndex=0;}};
    picks.onkeydown=e=>{if(e.key==='Enter'){e.preventDefault();choose();}};
    picks.onclick=choose;
  }
  dialog.append(form); document.body.append(dialog);
  dialog.onclose=()=>{if(showPaths===filter)showPaths=null;dialog.remove(); if(source) area.focus(); else editor.commands.focus();};
  cancel.onclick=()=>dialog.close();
  path.oninput=()=>{path.setCustomValidity('');filter();};
  form.onsubmit=e=>{
    e.preventDefault();
    const dest=path.value.trim().replace(/\\/g,'/');
    if(!dest || (/^[a-z][\w+.-]*:/i.test(dest) && !/^https?:\/\//i.test(dest))) {
      path.setCustomValidity(zh?'请使用相对路径或 HTTP(S) 网址':'Use a relative path or HTTP(S) URL');
      path.reportValidity();return;
    }
    const label=(name.value.trim()||dest.split('/').pop()||dest).replace(/[\\[\]]/g,'\\$&');
    const href=dest.replace(/[\s()<>"\[\]]/g,c=>'%'+c.charCodeAt(0).toString(16).toUpperCase());
    dialog.close();
    if(image){asked.delete(href);inserted=href;}
    insertReference((image?'!':'')+'['+label+']('+href+')');
  };
  dialog.showModal();path.focus();
}
function insertImageFile(file) {
  if(file.size>700*1024){note(zh?'图片过大，请使用图片路径':'Image too large. Insert an image path instead.',true);return;}
  const reader=new FileReader(), target=editor, raw=source;
  reader.onload=()=>{if(target===editor&&raw===source)insertReference('![image]('+reader.result+')');};
  reader.onerror=()=>note(zh?'无法读取图片':'Could not read image',true);
  reader.readAsDataURL(file);
}
for(const type of ['paste','drop'])window.addEventListener(type, e=>{
  if (!editor || !(stage.contains(e.target)||e.target===area)) return;
  const file=[...(e.clipboardData||e.dataTransfer).files].find(f=>/^image\/(png|jpeg|gif|webp)$/.test(f.type));
  if(!file)return;
  e.preventDefault();e.stopImmediatePropagation();
  if(type==='drop'&&!source){
    const hit=editor.view.posAtCoords({left:e.clientX,top:e.clientY});
    if(hit)editor.commands.setTextSelection(hit.pos);
  }
  if(!source&&editor.isActive('codeBlock')){note(T.unsafe,true);return;}
  insertImageFile(file);
},true);

const InlineFormula = InlineMath.extend({
  markdownTokenizer: { name: 'inlineMath', level: 'inline', start: src => src.indexOf('$'), tokenize: src => {
    const m = /^\$([^\s$](?:[^$]*[^\s$])?)\$(?![\d$])/.exec(src);
    return m ? { type: 'inlineMath', raw: m[0], latex: m[1] } : undefined;
  } },
  addInputRules() {
    return [new InputRule({ find: /(^|[^$\\])\$([^\s$](?:[^$\n]*[^\s$])?)\$$/, handler: ({ state: s, range, match }) => {
      if (match[0].includes('%leaf%')) return null;
      s.tr.replaceWith(range.from + match[1].length, range.to, this.type.create({ latex: match[2] }));
    } })];
  },
});
const BlockFormula = BlockMath.extend({
  addInputRules() {
    return [new InputRule({ find: /^\$\$([^$\n]+)\$\$$/, handler: ({ state: s, range, match }) => {
      const tr = s.tr, at = tr.doc.resolve(range.from), latex = match[1].trim();
      if (!latex || latex.includes('%leaf%') || at.parent.type.name !== 'paragraph' || at.end() !== range.to) return null;
      if (!at.node(-1).canReplaceWith(at.index(-1), at.indexAfter(-1), this.type)) return null;
      const start = at.before(), node = this.type.create({ latex });
      tr.replaceWith(start, at.after(), [node, tr.doc.type.schema.nodes.paragraph.create()]);
      tr.setSelection(TextSelection.create(tr.doc, start + node.nodeSize + 1));
    } })];
  },
});
const Formulas = Mathematics.extend({
  addExtensions() {
    const { inlineOptions, blockOptions, katexOptions } = this.options;
    return [BlockFormula.configure({ ...blockOptions, katexOptions: { ...katexOptions, displayMode: true } }), InlineFormula.configure({ ...inlineOptions, katexOptions })];
  },
});
const extensions = () => [StarterKit.configure({ link: false, underline: false }), InertLink, ImageRef, TableKit, TaskList, TaskItem.configure({nested:true}), Markdown, Formulas.configure({
  katexOptions: KATEX,
  inlineOptions: { onClick: (node, pos) => openFormula('inline', pos, node.attrs.latex) },
  blockOptions: { onClick: (node, pos) => openFormula('block', pos, node.attrs.latex) },
})];

// Compares meaningful characters so unsupported syntax is never silently dropped.
const signature = s => (s.replace(/^[\s>]*(?:[-+*]\s+)*\d+[.)]\s/gm, '').replace(/&nbsp;/g, '').replace(/&lt;/g, '<').replace(/&gt;/g, '>')
  .replace(/&quot;/g, '"').replace(/&#39;/g, "'").replace(/&amp;/g, '&').match(/\\\$|[\p{L}\p{N}[\]|!<]/gu) || []).join('');
const faithful = (src, out) => !/^---\n[\s\S]*?\n---(?:\n|$)/.test(src) && signature(src) === signature(out);
const eol = s => crlf ? s.replace(/\r?\n/g, '\r\n') : s;
const blank = () => { const d = editor.state.doc; return d.childCount === 1 && d.firstChild.type.name === 'paragraph' && !d.firstChild.content.size; };
function visualBody() {
  if (editor.state.doc.eq(baseDoc)) return rawBase;
  if (blank()) return '';
  const md = editor.getMarkdown().replace(/(?:\n(?:&nbsp;|\u00a0|[ \t])*)+$/, '');
  return eol(md + (/\n$/.test(rawBase) ? '\n' : ''));
}
const body = () => !source ? visualBody() : area.value === srcBase ? srcText : eol(area.value);
const snapshot = () => ({ title: title.value === titleBase ? titleRaw : title.value, body: body() });
const note = (text = '', bad = false) => { notice.textContent = text; notice.classList.toggle('bad', bad); };
const fill = text => { srcText = text; area.value = text; srcBase = area.value; };

// A standalone Markdown image can be returned as an inline node at the
// document root. Wrap it before ProseMirror initializes the selection.
function parseDocument(src) {
  const doc = editor.markdown.parse(src);
  for (const node of [doc, ...(doc.content || [])]) {
    if (node.type === 'doc' || node.type === 'blockquote') {
      node.content = node.content?.map(child => child.type === 'image'
        ? { type:'paragraph', content:[child] } : child);
    }
  }
  editor.schema.nodeFromJSON(doc).check();
  return doc;
}
function pasteMarkdown(text, _context, plain) {
  if (plain) return null;
  try {
    const src = text.replace(/\r\n?/g, '\n'), json = parseDocument(src);
    if (!faithful(src, editor.markdown.serialize(json))) return null;
    const doc = editor.schema.nodeFromJSON(json), size = doc.content.size;
    return size ? doc.slice(doc.firstChild.isTextblock ? 1 : 0, doc.lastChild.isTextblock ? size - 1 : size) : null;
  } catch { return null; }
}
function loadVisual(text) {
  const src = text.replace(/\r\n?/g, '\n');
  const make = content => new Editor({ element: stage, extensions: extensions(), content, contentType: 'markdown',
    editorProps: { attributes: { 'data-placeholder': T.body, 'aria-label': T.body, spellcheck: 'false' }, clipboardTextParser: pasteMarkdown },
    onUpdate: ({ editor: e }) => { if (e === editor) { refresh(); requestImages(); } },
    onTransaction: ({ editor: e, transaction: tr }) => {
      if (e !== editor) return;
      if (formula?.pos != null && tr.docChanged) { const r = tr.mapping.mapResult(formula.pos); if (r.deleted) closeFormula(); else formula.pos = r.pos; }
      updateTools();
    } });
  let ok = true;
  editor?.destroy(); editor = null; stage.replaceChildren();
  editor = make('');
  if (src) {
    try {
      const doc = parseDocument(src);
      editor.view.dispatch(editor.state.tr.replaceWith(0, editor.state.doc.content.size,
        editor.schema.nodeFromJSON(doc).content).setMeta('addToHistory', false).setMeta('preventUpdate', true));
    } catch { ok = false; }
  }
  // Let the trailing-paragraph plugin settle before recording the untouched document.
  editor.view.dispatch(editor.state.tr.setMeta('addToHistory', false).setMeta('preventUpdate', true));
  baseDoc = editor.state.doc; rawBase = text;
  try { return ok && faithful(src, editor.getMarkdown()); } catch { return false; }
}
function updateTools() {
  if (!editor) return;
  for (const t of TOOLS) {
    if (!t) continue;
    if (['image','file'].includes(t.id)) t.button.disabled = !source && editor.isActive('codeBlock');
    if (t.run) t.button.disabled = source || !t.run(editor.can().chain()).run();
    if (t.math) t.button.disabled = source || editor.isActive('codeBlock');
    if (t.on || t.id === 'source') t.button.setAttribute('aria-pressed', String(t.on ? !source && editor.isActive(...t.on) : source));
  }
  stage.classList.toggle('empty', blank());
}
function refresh() {
  if (!editor) return;
  const now = snapshot();
  window.memoDirty = failedSave || now.title !== saved.title || now.body !== saved.body ||
    (formula !== null && field.value !== formula.initial);
  state.textContent = pending ? T.saving : window.memoDirty ? T.dirty : saved.title ? T.clean : T.title;
  state.classList.toggle('dirty', window.memoDirty);
  stage.hidden = source; area.hidden = !source;
  updateTools();
}
function renderPreview() {
  preview.classList.remove('bad'); preview.replaceChildren();
  if (!field.value.trim()) return;
  try { katex.render(field.value, preview, { ...KATEX, throwOnError: true, displayMode: formula?.kind === 'block' }); }
  catch (e) { preview.classList.add('bad'); preview.textContent = String(e?.message || e); }
}
function openFormula(kind, pos = null, latex = '') {
  if (source) return;
  formula = { kind, pos, initial: latex }; label.textContent = T[kind]; field.value = latex; field.rows = kind === 'block' ? 3 : 1;
  removeButton.hidden = pos == null; panel.hidden = false; renderPreview(); field.focus(); field.select();
}
function newFormula(kind) {
  const { node, from, to } = editor.state.selection;
  if (node && /^(inline|block)Math$/.test(node.type.name)) openFormula(node.type.name.replace('Math', ''), from, node.attrs.latex);
  else openFormula(kind, null, editor.state.doc.textBetween(from, to, ' ').replace(/\$/g, ''));
}
function closeFormula(focus = false) { formula = null; panel.hidden = true; if (focus) { editor?.commands.focus(); refresh(); } }
function applyFormula() {
  if (!formula) return true;
  const { kind, pos } = formula, type = `${kind}Math`;
  const latex = kind === 'inline' ? field.value.trim().replace(/\s*\n\s*/g, ' ') : field.value.trim();
  if (latex.includes('$')) { preview.classList.add('bad'); preview.textContent = T.dollar; field.focus(); return false; }
  closeFormula(true);
  if (pos == null) {
    if (latex) editor.chain().focus().insertContent([{ type, attrs: { latex } }, ...(kind === 'block' ? [{ type: 'paragraph' }] : [])]).run();
    return true;
  }
  const node = editor.state.doc.nodeAt(pos);
  if (node?.type.name === type && node.attrs.latex !== latex) editor.commands.command(({ tr }) => {
    if (latex) tr.setNodeMarkup(pos, undefined, { ...node.attrs, latex }, node.marks); else tr.delete(pos, pos + node.nodeSize);
    return true;
  });
  return true;
}
function toggleSource() {
  if (!editor || !applyFormula()) return;
  const text = body(); note();
  if (!source) { fill(text); source = valid = true; }
  else if (valid && text === srcText) source = false;
  else { valid = loadVisual(text); source = !valid; if (!valid) note(T.unsafe, true); }
  refresh(); requestImages(); if (source) area.focus(); else editor.commands.focus();
}
let waitingToSave=false;
function save() {
  if (!editor || !applyFormula()) return;
  if (pending) { again = true; return; }
  if(new TextEncoder().encode(body()).length>1048576){
    note(zh?'正文超过 1 MiB，请缩小图片或改用引用':'Body exceeds 1 MiB. Resize images or use references.',true);
    return;
  }
  note(); pending = snapshot(); refresh();
  if(asking){waitingToSave=true;note(zh?'图片加载后将保存…':'Saving after images load…');return;}
  sendPending();
}
function sendPending() {
  try {
    const message = JSON.stringify(pending);
    window.ipc.postMessage(message);
  } catch (e) { window.savedMemo(false, String(e?.message || e)); }
}
window.savedMemo = (ok, message) => {
  if (!pending) return;
  failedSave = !ok;
  if (ok) saved = pending;
  const retry = ok && again;
  pending = null; again = false;
  note(message ? String(message) : ok ? '' : T.failed, !ok); refresh();
  if (retry && window.memoDirty) save();
};
window.startMemo = data => {
  // Only the embedded file editor receives tab navigation bindings.
  if (data.file && data.tabKeys?.length) window.addEventListener('keydown', e => {
    if (e.isComposing || e.metaKey || e.getModifierState('AltGraph') || document.querySelector('dialog[open]')) return;
    const entry=data.tabKeys.find(([,key,alt,ctrl,shift]) =>
      e.key.toLowerCase()===key && e.altKey===alt && e.ctrlKey===ctrl && e.shiftKey===shift);
    if (!entry) return;
    e.preventDefault();
    e.stopImmediatePropagation();
    if (!e.repeat) window.ipc.postMessage('tab:'+entry[0]);
  }, true);
  // Use the file preview stylesheet for the writing surface. Keep the toolbar and source view independent.
  const sheet = data.markdownCss.replace(/^body /m, '.stage ').replace(/^article /m, '.tiptap ');
  document.head.append(el('style', { textContent: sheet }));
  canBrowse=!!data.browse;paths=null;listing=false;showPaths=null;
  images = new Map(Object.entries(data.images || {}));
  zh = !!data?.zh; T = zh ? TEXT.zh : TEXT.en; document.documentElement.lang = zh ? 'zh-CN' : 'en';
  if (data.file) {
    title.readOnly=true;
    T={...T,keys:zh?'Ctrl+S 保存文件 · Ctrl+M 切换源码 · Esc 关闭':'Ctrl+S save file · Ctrl+M source · Esc close'};
  }
  title.placeholder = T.title; title.setAttribute('aria-label', T.title); area.setAttribute('aria-label', T.source); field.placeholder = T.field;
  saveButton.textContent = T.save; applyButton.textContent = T.apply; cancelButton.textContent = T.cancel; removeButton.textContent = T.remove; keys.textContent = T.keys;
  for (const t of TOOLS) if (t) {
    if(t.id==='image') t.button.textContent=zh?'图片':'Image';
    if(t.id==='file') t.button.textContent=zh?'文件':'File';
    t.button.title = zh ? t.zh : t.en; t.button.setAttribute('aria-label', t.button.title); }
  pending = null; again = false; closeFormula(); note();
  titleRaw = String(data?.title ?? ''); title.value = titleRaw; titleBase = title.value;
  const text = String(data?.body ?? ''); crlf = text.includes('\r\n');
  valid = loadVisual(text); source = !valid; fill(text);
  if (!valid) note(T.unsafe, true);
  asked.clear(); asking = null; inserted = '';
  editor.state.doc.descendants(node => { if (node.type.name === 'image' && asked.size<16 && node.attrs.src.length<=2048) asked.add(node.attrs.src); });
  saved = snapshot(); refresh();
  if (!titleRaw) title.focus(); else if (source) area.focus(); else editor.commands.focus('start');
};

for (const t of TOOLS) {
  if (!t) { nav.append(el('i')); continue; }
  t.button = el('button', { id: t.id, type: 'button', textContent: t.glyph });
  t.button.addEventListener('mousedown', e => e.preventDefault());
  t.button.addEventListener('click', () => { if (!editor) return; if (t.run) t.run(editor.chain().focus()).run(); else if (t.math) newFormula(t.math); else if (t.id==='image'||t.id==='file') referenceDialog(t.id==='image'); else toggleSource(); });
  nav.append(t.button);
}
title.addEventListener('keydown', e => {
  if (e.key !== 'Enter' || e.isComposing || !editor) return;
  e.preventDefault();
  if (source) area.focus(); else editor.commands.focus('start');
});
title.addEventListener('input', refresh); area.addEventListener('input', refresh); field.addEventListener('input', () => { renderPreview(); refresh(); });
saveButton.addEventListener('click', save); applyButton.addEventListener('click', applyFormula);
cancelButton.addEventListener('click', () => closeFormula(true)); removeButton.addEventListener('click', () => { field.value = ''; applyFormula(); });
field.addEventListener('keydown', e => { if (e.key === 'Enter' && !e.shiftKey && !e.isComposing && e.keyCode !== 229) { e.preventDefault(); applyFormula(); } });
for (const type of ['dragover', 'drop']) window.addEventListener(type, e => { if (e.dataTransfer?.types.includes('Files')) { e.preventDefault(); e.stopPropagation(); } }, true);
window.addEventListener('keydown', e => {
  if (e.isComposing || e.keyCode === 229) return;
  if (document.querySelector('dialog[open]')) return;
  const key = e.key.toLowerCase(), ctrl = e.ctrlKey && !e.altKey && !e.shiftKey && !e.metaKey;
  if (!(ctrl && (key === 's' || key === 'm')) && key !== 'escape') return;
  e.preventDefault(); e.stopPropagation();
  if (e.repeat) return;
  if (key === 's') save(); else if (key === 'm') toggleSource(); else if (formula) closeFormula(true);
  else if (!document.querySelector('dialog[open]')) window.ipc.postMessage('close');
}, true);

// The native window close button and Escape share the same draft guard.
window.requestMemoClose = () => {
  if (pending || waitingToSave || document.querySelector('dialog[open]')) return;
  const discard = () => window.ipc.postMessage('discard');
  if (!window.memoDirty) return discard();
  const prompt = el('dialog', {});
  prompt.style.cssText = 'background:#1b2736;color:#dbe6f3;border:1px solid #34475e;border-radius:8px;padding:18px';
  const keep = el('button', { textContent: zh ? '继续编辑' : 'Keep editing' });
  const drop = el('button', { textContent: zh ? '放弃修改' : 'Discard' });
  keep.onclick = () => prompt.close();
  drop.onclick = discard;
  prompt.onclose = () => prompt.remove();
  prompt.append(el('p', { textContent: zh ? '放弃尚未保存的更改？' : 'Discard unsaved changes?' }), keep, drop);
  document.body.append(prompt);
  prompt.showModal();
  keep.focus();
};
