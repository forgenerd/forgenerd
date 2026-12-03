<script lang="ts">
	import Icon from '#lib/components/Icon.svelte';
	import Status from '#lib/components/Status.svelte';
	import Confirm from '#lib/components/Confirm.svelte';
	import { onMount } from 'svelte';
	import { get, patch, del, errorMessage, type AppDetail, type EnvVar } from '#lib/api.ts';
	import { notify } from '#lib/toast.svelte.ts';
	import { ago, dateTime } from '#lib/format.ts';
	import type { AppSummary } from '#lib/types-board.ts';
	import { envRows, envPatch, secretsIntoImage, type EnvRow } from '#lib/envRows.ts';
	import EnvEditor from './EnvEditor.svelte';

	let { app, onchange }: { app: AppDetail; onchange: () => void | Promise<void> } = $props();

	let previews = $state<AppSummary[] | null>(null);
	let stored = $state<EnvVar[] | null>(null);
	let rows = $state<EnvRow[]>([]);
	let loadError = $state('');

	async function loadPreviews() {
		previews = await get<AppSummary[]>(`/apps?preview_of=${encodeURIComponent(app.id)}`);
	}
	onMount(() => {
		const load = async () => {
			try {
				await loadPreviews();
				loadError = '';
			} catch (e) {
				loadError = errorMessage(e);
			}
		};
		load();
		get<EnvVar[]>(`/apps/${app.id}/preview-env`)
			.then((vars) => {
				stored = vars;
				rows = envRows(vars);
			})
			.catch((e) => (loadError = errorMessage(e)));
		const timer = setInterval(load, 10_000);
		return () => clearInterval(timer);
	});

	let toggling = $state(false);
	async function setEnabled(enabled: boolean) {
		toggling = true;
		try {
			await patch(`/apps/${app.id}`, { previews_enabled: enabled });
			notify(enabled ? 'Previews on.' : 'Previews off. Existing previews stay until their pull requests close.');
			await onchange();
		} catch (e) {
			notify(errorMessage(e), 'bad');
		} finally {
			toggling = false;
		}
	}

	async function setLimit(input: HTMLInputElement) {
		const max = Number(input.value);
		if (!Number.isInteger(max) || max === app.max_previews) {
			input.value = String(app.max_previews);
			return;
		}
		toggling = true;
		try {
			await patch(`/apps/${app.id}`, { max_previews: max });
			notify(max < (previews?.length ?? 0) ? `Limit set to ${max}. Existing previews stay until their pull requests close.` : `Limit set to ${max}.`);
			await onchange();
		} catch (e) {
			input.value = String(app.max_previews);
			notify(errorMessage(e), 'bad');
		} finally {
			toggling = false;
		}
	}

	let saving = $state(false);
	let saveError = $state('');
	let exposeOpen = $state(false);
	let exposed = $state<string[]>([]);
	function save(e: SubmitEvent) {
		e.preventDefault();
		exposed = stored ? secretsIntoImage(stored, rows, app.build_method) : [];
		if (exposed.length) exposeOpen = true;
		else submit();
	}
	async function submit() {
		exposeOpen = false;
		if (!stored) return;
		const changes = envPatch(stored, rows);
		if (Object.keys(changes).length === 0) return;
		saving = true;
		saveError = '';
		try {
			stored = await patch<EnvVar[]>(`/apps/${app.id}/preview-env`, changes);
			rows = envRows(stored);
			notify('Saved. New previews start with these variables.');
		} catch (err) {
			saveError = errorMessage(err);
		} finally {
			saving = false;
		}
	}

	let deleteTarget = $state<AppSummary | null>(null);
	let deleteOpen = $state(false);
	let deleting = $state(false);
	async function remove() {
		if (!deleteTarget) return;
		deleting = true;
		try {
			await del(`/apps/${deleteTarget.id}?remove_volumes=true`);
			notify(`Deleted ${deleteTarget.name}.`);
			deleteOpen = false;
			await loadPreviews();
		} catch (e) {
			notify(errorMessage(e), 'bad');
		} finally {
			deleting = false;
		}
	}
</script>

<div class="grid gap-6">
	<section class="panel">
		<div class="panel-head">
			<h2>Pull request previews</h2>
			<div class="flex items-center gap-4">
				<label class="flex items-center gap-2 text-[13px] text-muted">
					At most
					<input class="input w-16 py-1" type="number" min="1" max="20" value={app.max_previews} disabled={toggling} onchange={(e) => setLimit(e.currentTarget)} aria-label="Previews at a time" />
				</label>
				<label class="flex cursor-pointer items-center gap-2 text-[13px] font-medium">
					<input type="checkbox" class="size-4" checked={app.previews_enabled} disabled={toggling} onchange={(e) => setEnabled(e.currentTarget.checked)} />
					Enabled
				</label>
			</div>
		</div>
		{#if loadError}
			<p role="alert" class="p-5 text-[13px] text-bad">Could not load previews: {loadError}</p>
		{:else if !previews}
			<p class="p-5 text-[13px] text-muted">Loading previews…</p>
		{:else}
			<ul class="divide-y divide-line">
				{#each previews as p (p.id)}
					<li class="flex flex-wrap items-center gap-x-4 gap-y-1 px-5 py-3 text-[13px]">
						<a class="link font-medium" href="/apps/{p.id}">PR #{p.pr_number}</a>
						<span class="flex items-center gap-1 text-muted"><Icon name="commit" size={15} /><span class="mono">{p.git_branch}</span></span>
						<Status status={p.status} />
						{#if p.domains[0]}
							<a class="link inline-flex items-center gap-1" href="https://{p.domains[0]}" target="_blank" rel="noopener noreferrer">{p.domains[0]} <Icon name="open_in_new" size={14} /></a>
						{/if}
						<span class="ml-auto text-muted" title={dateTime(p.last_deployment?.started_at)}>{p.last_deployment ? ago(p.last_deployment.started_at) : 'Not deployed'}</span>
						<button class="btn btn-ghost btn-sm btn-icon text-bad" aria-label="Delete {p.name}" onclick={() => { deleteTarget = p; deleteOpen = true; }}><Icon name="delete" size={17} /></button>
					</li>
				{:else}
					<li class="px-5 py-6 text-center text-muted">{app.previews_enabled ? 'No open pull requests have a preview.' : 'Previews are off.'}</li>
				{/each}
			</ul>
		{/if}
	</section>

	{#if stored}
		<form class="grid gap-3" onsubmit={save}>
			<EnvEditor bind:rows builds title="Preview variables" />
			{#if saveError}<p role="alert" class="rounded-md bg-bad-soft px-3 py-2 text-[13px] text-bad">{saveError}</p>{/if}
			<div>
				<button class="btn btn-primary" disabled={saving}>{saving ? 'Saving…' : 'Save variables'}</button>
			</div>
		</form>
	{/if}
</div>

<Confirm bind:open={deleteOpen} title="Delete {deleteTarget?.name ?? 'preview'}?" confirmLabel="Delete preview" danger busy={deleting} onconfirm={remove}>
	Stops it and deletes its data volumes. The next commit to PR #{deleteTarget?.pr_number} creates it again.
</Confirm>

<Confirm bind:open={exposeOpen} title="Pass secrets to the build?" confirmLabel="Save variables" onconfirm={submit}>
	{exposed.join(', ')} will be Docker build arguments. If the Dockerfile uses them, their values can be read from the built image with <code>docker history</code>.
</Confirm>
