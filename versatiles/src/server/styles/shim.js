// QuickJS has no web APIs. `URL` is the only one the library uses to build a
// style, and only to resolve an address against a base and read `href`.
globalThis.URL = class URL {
	constructor(url, base) {
		url = String(url);
		if (/^[a-z][a-z0-9+.-]*:/i.test(url)) {
			this.href = url;
			return;
		}
		const match = /^([a-z][a-z0-9+.-]*:)(\/\/[^/?#]+)([^?#]*)/i.exec(base ?? '');
		if (!match) throw new TypeError(`Invalid URL: ${url}`);
		const [, scheme, host, path] = match;
		if (url.startsWith('//')) this.href = scheme + url;
		else if (url.startsWith('/')) this.href = scheme + host + url;
		else this.href = scheme + host + (path.replace(/[^/]*$/, '') || '/') + url;
	}
};
