// This runs only in the bundled file editor. Let ProseMirror handle commands
// first, then supply the browser defaults missing from synthetic events.
e => {
  const doc=document, sel=getSelection(), dialog=doc.querySelector('dialog[open]');
  if (e.action) {
    const hit=doc.elementFromPoint(e.x,e.y);
    if (!hit || (dialog && !dialog.contains(hit))) return;
    if (e.action==='upward'||e.action==='downward') {
      for(let p=hit;p;p=p.parentElement) {
        if (p.scrollHeight>p.clientHeight && /auto|scroll/.test(getComputedStyle(p).overflowY)) {
          p.scrollTop+=e.action==='upward'?-90:90;
          return;
        }
      }
      return;
    }
    const button=hit.closest('button');
    if(button) {
      if(e.action==='down') button.click();
      return;
    }
    const target=hit.closest('input,textarea,[contenteditable]');
    if(!target || e.action==='up') return;
    target.focus();
    const range=doc.caretRangeFromPoint(e.x,e.y);
    if (target.isContentEditable && range && target.contains(range.startContainer)) {
      if(e.action==='drag')sel.extend(range.startContainer,range.startOffset);
      else sel.setBaseAndExtent(range.startContainer,range.startOffset,range.startContainer,range.startOffset);
    }
    return;
  }
  let n=doc.activeElement;
  if(!n || n===doc.body) {
    n=dialog?.querySelector('button,input')||doc.querySelector('textarea:not([hidden]),.tiptap');
    n?.focus();
  }
  if(!n)return;
  const exec=(cmd,v)=>doc.execCommand(cmd,false,v);
  if(e.paste!==undefined){exec('insertText',e.paste);return;}
  const {key:k,ctrlKey:ctrl,shiftKey:shift}=e;
  const codes={Enter:13,Escape:27,Tab:9,Backspace:8,Delete:46,ArrowLeft:37,ArrowUp:38,ArrowRight:39,ArrowDown:40};
  const event=new KeyboardEvent('keydown',{...e,bubbles:true,cancelable:true});
  Object.defineProperty(event,'keyCode',{value:codes[k]||k.toUpperCase().charCodeAt(0)});
  if(!n.dispatchEvent(event))return;
  if(e.altKey)return;
  if(dialog && k==='Escape'){dialog.close();return;}
  if(k==='Tab'){
    const controls=[...(dialog||doc).querySelectorAll('button:enabled,input:enabled,textarea,[contenteditable]')].filter(x=>x.offsetWidth);
    controls[(controls.indexOf(n)+(shift?-1:1)+controls.length)%controls.length]?.focus();
    return;
  }
  if(ctrl){
    const cmd={a:'selectAll',z:shift?'redo':'undo',y:'redo',i:'italic',b:'bold'}[k.toLowerCase()];
    if(cmd) exec(cmd);
    return;
  }
  if(k==='Enter') {
    if(n.matches('button'))n.click();
    else if(n.matches('textarea'))exec('insertText','\n');
    else exec(shift?'insertLineBreak':'insertParagraph');
  }else if(k==='Backspace'||k==='Delete')exec(k==='Delete'?'forwardDelete':'delete');
  else if(k.startsWith('Arrow')||k==='Home'||k==='End'){
    const forward=['ArrowRight','ArrowDown','End'].includes(k);
    const unit=['ArrowUp','ArrowDown'].includes(k)?'line':k.startsWith('Arrow')?'character':'lineboundary';
    sel.modify(shift?'extend':'move',forward?'forward':'backward',unit);
  }else if([...k].length===1)exec('insertText',k);
}
