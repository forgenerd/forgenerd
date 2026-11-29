<script lang="ts">
	import Icon from '#lib/components/Icon.svelte';
	import { onMount } from 'svelte';
	import { page } from '$app/state';
	import { get, post, patch, del, errorMessage, type ApiToken, type Registry, type Settings } from '#lib/api.ts';
	import { ago } from '#lib/format.ts';
	import { notify } from '#lib/toast.svelte.ts';
	import { session } from '#lib/session.svelte.ts';
	import Copy from '#lib/components/Copy.svelte';
	import Confirm from '#lib/components/Confirm.svelte';
	import Skeleton from '#lib/components/Skeleton.svelte';

	const tabs = [
		{ id: 'domain', label: 'Domain' },
		{ id: 'password', label: 'Password' },
		{ id: 'registries', label: 'Registries' },
		{ id: 'tokens', label: 'API tokens' }
	];
	const tab = $derived(tabs.find((t) => t.id === page.url.searchParams.get('tab'))?.id ?? 'domain');

	let settings = $state<Settings>({ root_domain: null, panel_domain: null, acme_email: null });
	let root = $state('');
	let tokens = $state<ApiToken[]>([]);
	let tokenName = $state('');
	let created = $state<{ name: string; token: string } | null>(null);
	let busy = $state(false);
	let error = $state('');
	let loaded = $state(false);
	let loadError = $state('');

	onMount(async () => {
		try {
			const [nextSettings, nextTokens, nextRegistries] = await Promise.all([
				get<Settings>('/settings'),
				get<ApiToken[]>('/auth/tokens'),
				get<Registry[]>('/registries')
			]);
			settings = nextSettings;
			root = settings.root_domain ?? '';
			tokens = nextTokens;
			registries = nextRegistries;
		} catch (e) {
			loadError = errorMessage(e);
		} finally {
			loaded = true;
		}
	});

	async function save(e: SubmitEvent) {
		e.preventDefault();
		busy = true;
		error = '';
		try {
			settings = await patch<Settings>('/settings', { root_domain: root.trim() || null });
			notify('Settings saved. Proxy updated.');
		} catch (err) {
			error = errorMessage(err);
		} finally {
			busy = false;
		}
	}

	async function createToken(e: SubmitEvent) {
		e.preventDefault();
		try {
			const t = await post<ApiToken & { token: string }>('/auth/tokens', { name: tokenName.trim() });
			created = { name: t.name, token: t.token };
			tokenName = '';
			tokens = await get<ApiToken[]>('/auth/tokens');
		} catch (err) {
			notify(errorMessage(err), 'bad');
		}
	}
	let pending = $state<ApiToken | null>(null);
	let confirmOpen = $state(false);
	function askRevoke(t: ApiToken) {
		pending = t;
		confirmOpen = true;
	}
	async function confirmed() {
		if (pending) await revoke(pending);
		confirmOpen = false;
	}
	// Registry logins
	let registries = $state<Registry[]>([]);
	let registryHost = $state('');
	let registryUser = $state('');
	let registryPassword = $state('');
	let registryBusy = $state(false);
	let registryError = $state('');
	let pendingRegistry = $state<Registry | null>(null);
	let registryConfirmOpen = $state(false);
	async function addRegistry(e: SubmitEvent) {
		e.preventDefault();
		registryBusy = true;
		registryError = '';
		try {
			const r = await post<Registry>('/registries', { host: registryHost, username: registryUser, password: registryPassword });
			registryHost = registryUser = registryPassword = '';
			registries = await get<Registry[]>('/registries');
			notify(`Added a login for ${r.host}.`);
		} catch (err) {
			registryError = errorMessage(err);
		} finally {
			registryBusy = false;
		}
	}
	function askRemoveRegistry(r: Registry) {
		pendingRegistry = r;
		registryConfirmOpen = true;
	}
	async function removeRegistry() {
		const r = pendingRegistry;
		registryConfirmOpen = false;
		if (!r) return;
		try {
			await del(`/registries/${r.id}`);
			registries = await get<Registry[]>('/registries');
			notify(`Removed the login for ${r.host}.`);
		} catch (err) {
			notify(errorMessage(err), 'bad');
		}
	}
	// Password change
	let currentPassword = $state('');
	let newPassword = $state('');
	let confirmPassword = $state('');
	let passwordBusy = $state(false);
	let passwordError = $state('');
	async function changePassword(e: SubmitEvent) {
		e.preventDefault();
		passwordError = '';
		if (newPassword !== confirmPassword) {
			passwordError = 'The new passwords do not match.';
			return;
		}
		passwordBusy = true;
		try {
			await post('/auth/password', { current_password: currentPassword, new_password: newPassword });
			currentPassword = newPassword = confirmPassword = '';
			notify('Password changed. Other sessions were signed out.');
		} catch (err) {
			passwordError = errorMessage(err);
		} finally {
			passwordBusy = false;
		}
	}

	async function revoke(t: ApiToken) {
		await del(`/auth/tokens/${t.id}`).catch((e) => notify(errorMessage(e), 'bad'));
		tokens = await get<ApiToken[]>('/auth/tokens');
		notify(`Revoked ${t.name}.`);
	}
</script>

<h1 class="page-title">Settings</h1>

{#if !loaded}
	<div class="mt-6 grid gap-6" aria-busy="true" aria-label="Loading settings">
		<section class="panel grid gap-4 p-5">
			<div class="grid gap-2"><Skeleton class="h-4 w-44" /><Skeleton class="h-3 w-96 max-w-full" /></div>
			<div class="grid gap-2"><Skeleton class="h-3 w-24" /><Skeleton class="h-9 w-full" /><Skeleton class="h-3 w-3/4" /></div>
		</section>
		<section class="panel overflow-hidden">
			<div class="grid gap-2 border-b border-line p-5"><Skeleton class="h-4 w-24" /><Skeleton class="h-3 w-80 max-w-full" /></div>
			{#each Array(3) as _, i (i)}<div class="flex items-center justify-between border-b border-line px-5 py-4 last:border-b-0"><Skeleton class="h-4 w-32" /><Skeleton class="h-3 w-24" /></div>{/each}
		</section>
	</div>
{:else if loadError}
	<p class="mt-6 rounded-md bg-bad-soft px-3 py-2 text-[13px] text-bad" role="alert">Could not load settings: {loadError}</p>
{:else}
<nav class="mt-6 flex overflow-x-auto overflow-y-hidden border-b border-line" aria-label="Settings sections">
	{#each tabs as t (t.id)}
		<a
			href="?tab={t.id}"
			aria-current={tab === t.id ? 'page' : undefined}
			data-sveltekit-replacestate
			class="relative px-3.5 py-2.5 text-[13.5px] font-medium whitespace-nowrap hover:bg-hover {tab === t.id
				? 'text-accent-text'
				: 'text-muted hover:text-text'}"
			>{t.label}{#if tab === t.id}<span class="absolute inset-x-2 bottom-0 h-[2px] rounded-t-[2px] bg-accent-text"></span>{/if}</a
		>
	{/each}
</nav>

{#if tab === 'domain'}
<form class="panel mt-6" onsubmit={save}>
	<div class="panel-head"><h2>Domain</h2></div>
	<div class="grid gap-4 p-5">
		<label>
			<span class="label">Root domain</span>
			<input class="input max-w-md" bind:value={root} placeholder="example.com" spellcheck="false" />
		</label>
		{#if root.trim()}
			<dl class="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1.5 text-[13px]">
				<dt class="text-muted">Panel</dt><dd><code>https://hero.{root.trim()}</code></dd>
				<dt class="text-muted">Apps</dt><dd><code>&lt;app&gt;.{root.trim()}</code></dd>
				<dt class="text-muted">DNS</dt><dd><code>*.{root.trim()}</code> → A record to this server</dd>
			</dl>
		{/if}
		{#if error}<p role="alert" class="text-[13px] text-bad">{error}</p>{/if}
	</div>
	<div class="flex justify-end border-t border-line px-5 py-3"><button class="btn btn-primary" disabled={busy}>{#if busy}<Icon name="progress_activity" size={18} class="animate-spin motion-reduce:animate-none" />{/if}{busy ? 'Saving…' : 'Save'}</button></div>
</form>
{:else if tab === 'password'}
<form class="panel mt-6" onsubmit={changePassword}>
	<div class="panel-head"><h2>Password</h2></div>
	<div class="grid gap-4 p-5 sm:grid-cols-3">
		<input type="text" class="hidden" autocomplete="username" value={session.user?.email ?? ''} readonly aria-hidden="true" tabindex="-1" />
		<label>
			<span class="label">Current password</span>
			<input class="input" type="password" bind:value={currentPassword} required autocomplete="current-password" />
		</label>
		<label>
			<span class="label">New password</span>
			<input class="input" type="password" bind:value={newPassword} required minlength="12" autocomplete="new-password" />
			<span class="mt-1 block text-xs text-muted">At least 12 characters.</span>
		</label>
		<label>
			<span class="label">Repeat new password</span>
			<input class="input" type="password" bind:value={confirmPassword} required minlength="12" autocomplete="new-password" />
		</label>
		{#if passwordError}<p role="alert" class="text-[13px] text-bad sm:col-span-3">{passwordError}</p>{/if}
	</div>
	<div class="flex items-center justify-between gap-3 border-t border-line px-5 py-3">
		<p class="text-xs text-muted">Signs out every other browser. API tokens keep working.</p>
		<button class="btn btn-primary" disabled={passwordBusy}>{#if passwordBusy}<Icon name="progress_activity" size={18} class="animate-spin motion-reduce:animate-none" />{/if}{passwordBusy ? 'Changing…' : 'Change password'}</button>
	</div>
</form>
{:else if tab === 'registries'}
<section class="panel mt-6">
	<div class="panel-head"><h2>Container registries</h2></div>
	<p class="border-b border-line px-5 py-3 text-[13px] text-muted">
		Logins for private images. Image apps, Compose stacks and Dockerfile builds use the login matching the image's registry, for example <code>ghcr.io</code>. Use an access token with read access instead of your password.
	</p>
	<ul class="divide-y divide-line">
		{#each registries as r (r.id)}
			<li class="flex items-center gap-3 px-5 py-3">
				<code class="flex-1 font-medium">{r.host}</code>
				<span class="text-xs text-muted">{r.username} · added {ago(r.created_at)}</span>
				<button class="btn btn-ghost btn-sm text-bad" onclick={() => askRemoveRegistry(r)}><Icon name="delete" size={17} /> Remove</button>
			</li>
		{:else}<li class="px-5 py-5 text-center text-[13px] text-muted">No registry logins. Public images need none.</li>{/each}
	</ul>
	<form class="grid gap-3 border-t border-line p-5 sm:grid-cols-[1fr_1fr_1fr_auto] sm:items-end" onsubmit={addRegistry}>
		<label>
			<span class="label">Registry</span>
			<input class="input" bind:value={registryHost} required maxlength="253" placeholder="ghcr.io" spellcheck="false" autocomplete="off" />
		</label>
		<label>
			<span class="label">Username</span>
			<input class="input" bind:value={registryUser} required maxlength="256" spellcheck="false" autocomplete="off" />
		</label>
		<label>
			<span class="label">Access token</span>
			<input class="input" type="password" bind:value={registryPassword} required maxlength="4096" autocomplete="new-password" />
		</label>
		<button class="btn" disabled={registryBusy}>{#if registryBusy}<Icon name="progress_activity" size={18} class="animate-spin motion-reduce:animate-none" />{:else}<Icon name="add" size={18} />{/if} Add login</button>
		{#if registryError}<p role="alert" class="text-[13px] text-bad sm:col-span-4">{registryError}</p>{/if}
	</form>
</section>
{:else if tab === 'tokens'}
<section class="panel mt-6">
	<div class="panel-head"><h2>API tokens</h2></div>
	{#if created}
		<div class="border-b border-line bg-warn-soft p-5">
			<p class="text-[13px] font-medium">Copy the token for “{created.name}” now. It will not be shown again.</p>
			<div class="mt-2 flex items-center gap-1">
				<code class="input flex items-center overflow-x-auto bg-surface whitespace-nowrap">{created.token}</code>
				<Copy value={created.token} label="Copy token" />
			</div>
			<button class="btn btn-sm mt-3" onclick={() => (created = null)}>Done</button>
		</div>
	{/if}
	<ul class="divide-y divide-line">
		{#each tokens as t (t.id)}
			<li class="flex items-center gap-3 px-5 py-3">
				<span class="flex-1 font-medium">{t.name}</span>
				<span class="text-xs text-muted">created {ago(t.created_at)}</span>
				<button class="btn btn-ghost btn-sm text-bad" onclick={() => askRevoke(t)}><Icon name="delete" size={17} /> Revoke</button>
			</li>
		{:else}<li class="px-5 py-5 text-center text-[13px] text-muted">No API tokens.</li>{/each}
	</ul>
	<form class="flex gap-2 border-t border-line p-5" onsubmit={createToken}>
		<input class="input max-w-xs" bind:value={tokenName} required maxlength="100" placeholder="github-actions" aria-label="Token name" />
		<button class="btn"><Icon name="add" size={18} /> Create token</button>
	</form>
</section>
{/if}
{/if}

<Confirm bind:open={registryConfirmOpen} title="Remove registry login?" confirmLabel="Remove" danger onconfirm={removeRegistry}>
	{#if pendingRegistry}{`Deploys that pull private images from ${pendingRegistry.host} will fail until a login is added again. Running apps keep running.`}{/if}
</Confirm>

<Confirm bind:open={confirmOpen} title="Revoke API token?" confirmLabel="Revoke" danger onconfirm={confirmed}>
	{#if pending}{`${pending.name} stops working immediately. Scripts using it will get 401 errors.`}{/if}
</Confirm>
