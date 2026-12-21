function (text, origin) {
    const el = document.activeElement
    if (location.origin !== origin || !el || el.disabled || el.readOnly) return false
    if (!(el instanceof HTMLTextAreaElement || (el instanceof HTMLInputElement &&
        ['text','search','email','tel','url','password'].includes(el.type)))) return false
    const proto = el instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype
    Object.getOwnPropertyDescriptor(proto, 'value').set.call(el, text)
    el.dispatchEvent(new Event('input', {bubbles: true}))
    el.dispatchEvent(new Event('change', {bubbles: true}))
    return true
}
