<script lang="ts">
	import Icon from '#lib/components/Icon.svelte';
	import Confirm from '#lib/components/Confirm.svelte';
	import { untrack } from 'svelte';
	import { get, patch, errorMessage, type AppDetail, type CertStatus } from '#lib/api.ts';
	import { parseUtc } from '#lib/format.ts';
	import { notify } from '#lib/toast.svelte.ts';
	import { internalAddress } from '#lib/types-board.ts';

	let { app: live, onchange }: { app: AppDetail; onchange: () => void } = $props();
	// The form edits a snapshot; the parent remounts this component when domains change.
	const app = untrack(() => live);

	const saved = () => app.domains.map((d) => ({ hostname: d.hostname, force_https: d.force_https, redirect_to: d.redirect_to }));
	let rows = $state(saved());
	let fresh = $state('');
	let busy = $state(false);
	let toggling = $state(false);
	const dirty = $derived(JSON.stringify(rows) !== JSON.stringify(saved()));

	/** A domain redirects only to a hostname this app serves itself. */
	function targets(hostname: string): string[] {
		const served = rows.filter((r) => !r.redirect_to && r.hostname !== hostname).map((r) => r.hostname);
		return app.default_domain ? [app.default_domain, ...served] : served;
	}
	/** Redirects that pointed at a hostname which is no longer served fall back to serving. */
	function release(hostname: string) {
		for (const r of rows) if (r.redirect_to === hostname) r.redirect_to = null;
	}
	/** Hostnames the proxy serves right now: none while the app is not exposed. */
	const served = app.exposed ? [...(app.default_domain ? [app.default_domain] : []), ...app.domains.map((d) => d.hostname)] : [];
	const internal = internalAddress(app);

	// Certificate state per served hostname, read from what the proxy actually serves.
	let certs = $state<Record<string, CertStatus>>({});
	let checking = $state(false);
	async function check() {
		if (served.length === 0) return;
		checking = true;
		try {
			const list = await get<CertStatus[]>(`/apps/${app.id}/certificates`);
			certs = Object.fromEntries(list.map((c) => [c.hostname, c]));
		} catch (e) {
			notify(errorMessage(e), 'bad');
		} finally {
			checking = false;
		}
	}
	$effect(() => {
		check();
	});

	function expiry(c: CertStatus): string {
		const d = parseUtc(c.not_after);
		if (!d) return '';
		const ms = d.getTime() - Date.now();
		if (ms <= 0) return 'expired';
		const hours = Math.floor(ms / 3_600_000);
		if (hours < 48) return hours < 1 ? 'expires within the hour' : `expires in ${hours} h`;
		return `expires in ${Math.floor(hours / 24)} days`;
	}

	/** Why a hostname has no certificate: an undeployed app has no route yet. */
	function pendingReason(c: CertStatus): string {
		if (!app.active_deployment_id) return 'the app has not been deployed yet, so nothing is routed to it';
		return c.detail ?? 'waiting for the certificate authority';
	}

	async function setExposed(exposed: boolean) {
		toggling = true;
		try {
			await patch(`/apps/${app.id}`, { exposed });
			notify(exposed ? 'App exposed. Routes updated.' : 'App is now internal only. Public routes removed.');
			onchange();
		} catch (e) {
			notify(errorMessage(e), 'bad');
		} finally {
			toggling = false;
		}
	}

	function add(e: SubmitEvent) {
		e.preventDefault();
		const h = fresh.trim().toLowerCase();
		if (h && h !== app.default_domain && !rows.some((r) => r.hostname === h)) rows.push({ hostname: h, force_https: true, redirect_to: null });
		fresh = '';
	}

	let authUser = $state('');
	let authPassword = $state('');
	let authEditing = $state(!app.basic_auth_user);
	let authBusy = $state(false);
	let removeOpen = $state(false);
	async function setAuth(basic_auth: { username: string; password: string } | null) {
		authBusy = true;
		try {
			await patch(`/apps/${app.id}`, { basic_auth });
			notify(basic_auth ? 'Password required. Routes updated.' : 'Password removed. Routes updated.');
			removeOpen = false;
			onchange();
		} catch (e) {
			notify(errorMessage(e), 'bad');
		} finally {
			authBusy = false;
		}
	}
	function submitAuth(e: SubmitEvent) {
		e.preventDefault();
		setAuth({ username: authUser.trim(), password: authPassword });
	}

	async function save() {
		busy = true;
		try {
			await patch(`/apps/${app.id}`, { domains: rows });
			notify('Domains saved. Routes updated.');
			onchange();
		} catch (e) {
			notify(errorMessage(e), 'bad');
		} finally {
			busy = false;
		}
	}
</script>

{#snippet cert(hostname: string)}
	{#if certs[hostname]}
		{@const c = certs[hostname]}
		<p class="mt-0.5 flex items-start gap-1.5 text-xs {c.state === 'issued' ? 'text-ok' : c.state === 'local_ca' ? 'text-muted' : c.state === 'pending' ? 'text-warn' : 'text-bad'}">
			{#if c.state === 'issued' || c.state === 'local_ca'}<Icon name="verified_user" size={16} class="mt-px shrink-0" />{:else if c.state === 'pending'}<Icon name="gpp_maybe" size={16} class="mt-px shrink-0" />{:else}<Icon name="gpp_bad" size={16} class="mt-px shrink-0" />{/if}
			<span>
				{#if c.state === 'issued'}Certificate by {c.issuer}{#if expiry(c)} · {expiry(c)}{/if}
				{:else if c.state === 'local_ca'}Local certificate (not publicly trusted; renewed automatically){#if expiry(c)} · {expiry(c)}{/if}
				{:else if c.state === 'expired'}Certificate by {c.issuer} has expired
				{:else if c.state === 'pending'}No certificate yet: {pendingReason(c)}
				{:else}Could not check: {c.detail}{/if}
			</span>
		</p>
	{:else if checking && served.includes(hostname)}
		<p class="mt-0.5 text-xs text-muted">Checking certificate…</p>
	{/if}
{/snippet}

<div class="grid gap-6">
<section class="panel">
	<div class="panel-head">
		<h2>Domains</h2>
		<div class="flex items-center gap-2">
			{#if served.length > 0}
				<button class="btn btn-ghost btn-sm" disabled={checking} onclick={check}>
					<Icon name="refresh" size={17} class={checking ? 'animate-spin motion-reduce:animate-none' : ''} /> Check certificates
				</button>
			{/if}
			<label class="flex cursor-pointer items-center gap-2 pl-2 text-[13px] font-medium">
				<input type="checkbox" class="size-4" checked={app.exposed} disabled={toggling} onchange={(e) => setExposed(e.currentTarget.checked)} />
				Public
			</label>
		</div>
	</div>
	<ul class="divide-y divide-line border-b border-line {app.exposed ? '' : 'opacity-60'}">
		<li class="px-5 py-3">
			{#if app.default_domain}
				<div class="flex flex-wrap items-center gap-2">
					<a href="https://{app.default_domain}" target="_blank" rel="noreferrer" class="flex min-w-0 items-center gap-1.5 font-medium hover:underline">
						<span class="truncate">{app.default_domain}</span><Icon name="open_in_new" size={16} class="shrink-0 text-muted" />
					</a>
					<span class="rounded-md border border-line px-1.5 text-xs text-muted">default</span>
				</div>
				{#if app.exposed}{@render cert(app.default_domain)}{:else}<p class="mt-0.5 text-xs text-muted">Private</p>{/if}
			{:else}
				<p class="text-[13px] text-muted">
					No default domain · <a class="link" href="/settings">Set root domain</a>
				</p>
			{/if}
		</li>
		{#each rows as r, i (r.hostname)}
			<li class="flex flex-wrap items-center gap-3 px-5 py-3">
				<div class="w-full min-w-0 sm:w-auto sm:flex-1">
					<a href="https://{r.hostname}" target="_blank" rel="noreferrer" class="flex items-center gap-1.5 font-medium hover:underline">
						<span class="truncate">{r.hostname}</span><Icon name="open_in_new" size={16} class="shrink-0 text-muted" />
					</a>
					{#if !app.domains.some((d) => d.hostname === r.hostname)}
						<p class="mt-0.5 text-xs text-muted">Not saved yet</p>
					{:else if app.exposed}{@render cert(r.hostname)}{/if}
				</div>
				<select
					class="input w-auto max-w-full flex-1 sm:flex-none"
					aria-label="What {r.hostname} does"
					value={r.redirect_to ?? ''}
					onchange={(e) => {
						r.redirect_to = e.currentTarget.value || null;
						if (r.redirect_to) release(r.hostname);
					}}
				>
					<option value="">Serve app</option>
					{#each targets(r.hostname) as t (t)}<option value={t}>Redirect to {t}</option>{/each}
					{#if r.redirect_to && !targets(r.hostname).includes(r.redirect_to)}<option value={r.redirect_to}>Redirect to {r.redirect_to}</option>{/if}
				</select>
				<label class="flex items-center gap-2 text-[13px] text-muted">
					<input type="checkbox" bind:checked={r.force_https} /> Force HTTPS
				</label>
				<button
					class="btn btn-ghost btn-sm btn-icon"
					aria-label="Remove {r.hostname}"
					onclick={() => {
						release(r.hostname);
						rows.splice(i, 1);
					}}><Icon name="close" size={18} /></button
				>
			</li>
		{/each}
	</ul>
	<form class="flex gap-2 px-5 py-3" onsubmit={add}>
		<input class="input" placeholder="www.example.com" bind:value={fresh} aria-label="Custom domain" spellcheck="false" />
		<button class="btn shrink-0"><Icon name="add" size={18} /> Add domain</button>
	</form>
	{#if dirty || busy}
		<div class="flex items-center justify-end gap-2 border-t border-line px-5 py-3">
			<span class="mr-auto text-xs text-muted">Unsaved changes</span>
			<button class="btn" disabled={busy} onclick={() => (rows = saved())}>Discard</button>
			<button class="btn btn-primary" disabled={busy} onclick={save}>{#if busy}<Icon name="progress_activity" size={18} class="animate-spin motion-reduce:animate-none" />{/if}{busy ? 'Saving…' : 'Save domains'}</button>
		</div>
	{/if}
</section>

<section class="panel">
	<div class="panel-head">
		<h2>Password protection</h2>
		{#if !app.preview_of && !authEditing && app.basic_auth_user}
			<div class="flex gap-2">
				<button class="btn btn-sm" onclick={() => { authUser = app.basic_auth_user ?? ''; authEditing = true; }}>Change</button>
				<button class="btn btn-ghost btn-sm text-bad" onclick={() => (removeOpen = true)}>Remove</button>
			</div>
		{/if}
	</div>
	{#if app.preview_of}
		<p class="flex items-center gap-1.5 px-5 py-3 text-[13px] text-muted">
			<Icon name="lock" size={18} class="shrink-0" /> Same as <a class="link" href="/apps/{app.preview_of}?tab=domains">the app it previews</a>
		</p>
	{:else if !authEditing && app.basic_auth_user}
		<p class="flex min-w-0 items-center gap-1.5 px-5 py-3 text-[13px]">
				<Icon name="lock" size={18} class="shrink-0 text-muted" />
				<span class="truncate">Required on every domain · username <span class="font-medium">{app.basic_auth_user}</span></span>
		</p>
	{:else}
		<form class="flex flex-wrap gap-2 p-5" onsubmit={submitAuth}>
			<input class="input min-w-0 flex-1" placeholder="Username" aria-label="Username" autocomplete="off" spellcheck="false" required bind:value={authUser} />
			<input class="input min-w-0 flex-1" type="password" placeholder="Password, 8+ characters" aria-label="Password" autocomplete="new-password" minlength="8" maxlength="72" required bind:value={authPassword} />
			{#if app.basic_auth_user}<button type="button" class="btn" onclick={() => { authEditing = false; authPassword = ''; }}>Cancel</button>{/if}
			<button class="btn btn-primary" disabled={authBusy}>{#if authBusy}<Icon name="progress_activity" size={18} class="animate-spin motion-reduce:animate-none" />{/if}Require password</button>
		</form>
	{/if}
</section>
</div>

<Confirm bind:open={removeOpen} title="Remove password?" confirmLabel="Remove password" danger busy={authBusy} onconfirm={() => setAuth(null)}>
	Anyone with the address can open {app.name} again.
</Confirm>
