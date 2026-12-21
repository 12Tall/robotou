(() => {
    if (document.readyState !== 'complete' || location.href === 'about:blank') return null
    const root = document.scrollingElement || document.documentElement
    const el = document.activeElement
    return JSON.stringify({
        url: location.href,
        width: Math.max(innerWidth, root.scrollWidth),
        height: Math.max(innerHeight, root.scrollHeight),
        editable: !!el && !el.disabled && !el.readOnly &&
            (el instanceof HTMLTextAreaElement || (el instanceof HTMLInputElement &&
                ['text','search','email','tel','url','password'].includes(el.type)))
    })
})()
