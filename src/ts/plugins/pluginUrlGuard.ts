const URL_BLACKLIST = [
    'risuai.xyz',
    'risuai.net',
    'sionyw.com',
]

function isLoopbackHost(hostname: string): boolean {
    const clean = hostname.toLowerCase().replace(/^\[|\]$/g, '').replace(/\.+$/, '')
    if (
        clean === 'localhost' ||
        clean.endsWith('.localhost') ||
        clean === '::1' ||
        clean === '::' ||
        clean === '0.0.0.0' ||
        clean.startsWith('127.')
    ) {
        return true
    }
    return (
        clean.startsWith('::ffff:127.') ||
        clean === '::ffff:0.0.0.0' ||
        /^::ffff:7f[0-9a-f]{2}:[0-9a-f]{1,4}$/.test(clean) ||
        clean === '::ffff:0:0'
    )
}

function isLinkLocalHost(hostname: string): boolean {
    const clean = hostname.toLowerCase().replace(/^\[|\]$/g, '').replace(/\.+$/, '')
    return (
        clean.startsWith('169.254.') ||
        /^fe[89ab][0-9a-f]:/.test(clean) ||
        /^fe[89ab][0-9a-f]%/.test(clean) ||
        clean.startsWith('::ffff:169.254.') ||
        /^::ffff:a9fe:[0-9a-f]{1,4}$/.test(clean)
    )
}

function effectivePort(parsed: URL): string {
    if (parsed.port) return parsed.port
    return parsed.protocol === 'https:' ? '443' : '80'
}

function parseCurrentOriginUrl(currentLocationHref?: string): URL | null {
    const href = currentLocationHref ?? (typeof location !== 'undefined' ? location.href : undefined)
    if (!href) return null
    try {
        return new URL(href)
    } catch {
        return null
    }
}

export function assertPluginUrlAllowed(url: string, currentLocationHref?: string): URL {
    if (typeof url !== 'string') {
        throw new Error('Invalid URL')
    }
    const trimmed = url.trim()
    if (!trimmed || !/^https?:\/\//i.test(trimmed)) {
        throw new Error('Plugin requests must use an explicit http:// or https:// URL.')
    }

    let parsed: URL
    try {
        parsed = new URL(trimmed)
    } catch {
        throw new Error('Invalid URL')
    }

    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
        throw new Error('Plugin requests must use http:// or https://.')
    }

    const hostname = parsed.hostname.toLowerCase().replace(/\.+$/, '')
    for (const blocked of URL_BLACKLIST) {
        if (hostname === blocked || hostname.endsWith('.' + blocked)) {
            throw new Error(`Requests to ${blocked} are blocked for security reasons.`)
        }
    }

    if (isLinkLocalHost(parsed.hostname)) {
        throw new Error('Requests to link-local or metadata addresses are blocked for security reasons.')
    }

    const currentUrl = parseCurrentOriginUrl(currentLocationHref)
    if (currentUrl) {
        if (parsed.origin === currentUrl.origin) {
            throw new Error('Same-origin requests from plugins are blocked for security reasons.')
        }
        if (
            isLoopbackHost(parsed.hostname) &&
            isLoopbackHost(currentUrl.hostname) &&
            effectivePort(parsed) === effectivePort(currentUrl)
        ) {
            throw new Error('Requests targeting the app loopback origin are blocked for security reasons.')
        }
    }

    if (
        parsed.pathname === '/__desktop' ||
        parsed.pathname.startsWith('/__desktop/') ||
        parsed.pathname === '/__client' ||
        parsed.pathname.startsWith('/__client/')
    ) {
        throw new Error('Requests to PocketRisu Desktop internal endpoints are blocked.')
    }

    return parsed
}
