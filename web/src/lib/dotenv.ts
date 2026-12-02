/**
 * Parses pasted `.env` text the way dotenv does: `KEY=value` lines, an optional
 * `export ` prefix, `#` comments, and single, double or unquoted values. Double quotes
 * allow \n, \r, \t, \" and \\ escapes; single quotes are literal. Quoted values may span
 * lines. A later line wins over an earlier one with the same name.
 */
export type DotenvResult = { vars: Map<string, string>; errors: string[] };

const KEY = /^[A-Za-z_][A-Za-z0-9_]*$/;
const ESCAPES: Record<string, string> = { n: '\n', r: '\r', t: '\t', '"': '"', '\\': '\\' };

export function parseDotenv(text: string): DotenvResult {
	const lines = text.replace(/\r\n?/g, '\n').split('\n');
	const vars = new Map<string, string>();
	const errors: string[] = [];

	for (let i = 0; i < lines.length; i++) {
		const lineNo = i + 1;
		const raw = lines[i];
		const line = raw.trim();
		if (!line || line.startsWith('#')) continue;

		const eq = raw.indexOf('=');
		if (eq < 0) {
			errors.push(`Line ${lineNo}: expected NAME=value`);
			continue;
		}
		const key = raw.slice(0, eq).trim().replace(/^export\s+/, '');
		// Untrimmed at the end, so a quoted value keeps trailing spaces before a line break.
		let rest = raw.slice(eq + 1).trimStart();
		if (!KEY.test(key)) {
			errors.push(`Line ${lineNo}: ${key || '(empty)'} is not a valid name`);
			continue;
		}

		const quote = rest[0];
		if (quote !== '"' && quote !== "'") {
			// An unquoted value ends at a comment that follows whitespace.
			vars.set(key, rest.replace(/(^|\s)#.*$/, '').trim());
			continue;
		}

		// Read the quoted value, continuing onto the next lines until the closing quote.
		rest = rest.slice(1);
		let value = '';
		let closed = false;
		for (;;) {
			for (let j = 0; j < rest.length; j++) {
				const c = rest[j];
				if (c === quote) {
					closed = true;
					break;
				}
				if (quote === '"' && c === '\\' && j + 1 < rest.length) {
					const next = rest[++j];
					value += ESCAPES[next] ?? `\\${next}`;
				} else {
					value += c;
				}
			}
			if (closed || i + 1 >= lines.length) break;
			value += '\n';
			rest = lines[++i];
		}
		if (closed) vars.set(key, value);
		else errors.push(`Line ${lineNo}: ${key} has no closing ${quote}`);
	}
	return { vars, errors };
}
