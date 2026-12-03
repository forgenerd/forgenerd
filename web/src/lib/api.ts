export class ApiError extends Error {
	constructor(
		public status: number,
		message: string
	) {
		super(message);
	}
}

/** JSON request to the forgenerd API. State-changing calls carry the JSON content type. */
export async function api<T>(method: string, path: string, body?: unknown): Promise<T> {
	const res = await fetch(`/api/v1${path}`, {
		method,
		credentials: 'same-origin',
		headers: method === 'GET' ? {} : { 'Content-Type': 'application/json' },
		body: body === undefined ? undefined : JSON.stringify(body)
	});
	if (!res.ok) {
		const data = await res.json().catch(() => ({}));
		throw new ApiError(res.status, data.error ?? res.statusText);
	}
	if (res.status === 204) return undefined as T;
	const type = res.headers.get('content-type') ?? '';
	return (type.includes('json') ? res.json() : res.text()) as Promise<T>;
}

export const get = <T>(path: string) => api<T>('GET', path);
export const post = <T>(path: string, body: unknown = {}) => api<T>('POST', path, body);
export const patch = <T>(path: string, body: unknown) => api<T>('PATCH', path, body);
export const del = <T = void>(path: string) => api<T>('DELETE', path);

/** Apply saved container configuration to a deployed app. */
export async function queueRedeploy(appId: string, required: boolean): Promise<void> {
	if (required) await post(`/apps/${appId}/deploy`);
}

/** WebSocket URL for an API path on the current origin (ws:// or wss://). */
export function wsUrl(path: string): string {
	const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
	return `${proto}//${location.host}/api/v1${path}`;
}

export function errorMessage(e: unknown): string {
	return e instanceof Error ? e.message : String(e);
}

export type AppStatus = 'running' | 'stopped' | 'building' | 'failed' | 'unhealthy';
export type DeployStatus = 'queued' | 'building' | 'healthy' | 'failed' | 'rolled_back';
export type DeployType = 'draft' | 'image' | 'git' | 'compose';

export interface User {
	id: string;
	email: string;
	role: string;
	created_at: string;
}

export interface Node {
	id: string;
	name: string;
	mode: string;
	public_ip: string | null;
	status: string;
	last_seen_at: string;
	created_at: string;
}

export interface Project {
	id: string;
	name: string;
	created_at: string;
}

export interface App {
	id: string;
	project_id: string;
	node_id: string;
	name: string;
	deploy_type: DeployType;
	image_name: string | null;
	git_repo_url: string | null;
	git_branch: string | null;
	build_method: string | null;
	/** Git apps: directory inside the repository to build from; null = the root. */
	build_dir: string | null;
	compose_service: string | null;
	container_port: number;
	healthcheck_path: string | null;
	active_container_id: string | null;
	active_deployment_id: string | null;
	status: AppStatus;
	/** Served publicly: default domain (<name>.<root>) plus custom domains. */
	exposed: boolean;
	/** Hard memory limit in MiB; null = unlimited. Image and git apps only. */
	memory_limit_mb: number | null;
	/** CPU limit in cores; null = unlimited. Image and git apps only. */
	cpu_limit: number | null;
	/** Health check deadline for new deployments; null = 30 seconds. */
	health_timeout_secs: number | null;
	/** Run with /bin/sh -c before each new version takes traffic. Image and git apps only. */
	release_command: string | null;
	/** Username for HTTP basic auth on every public hostname; null = no password. */
	basic_auth_user: string | null;
	/** Previews: the app this previews, and its pull request number. */
	preview_of: string | null;
	pr_number: number | null;
	/** Git apps: deploy a preview of each pull request from the same repository. */
	previews_enabled: boolean;
	/** Previews at a time (1-20); further pull requests wait for one to close. */
	max_previews: number;
	created_at: string;
	updated_at: string;
}

export interface Domain {
	id: string;
	hostname: string;
	force_https: boolean;
	/** Another hostname of this app that this domain 301-redirects to; null = served. */
	redirect_to: string | null;
	created_at: string;
}

export interface EnvVar {
	key: string;
	value: string | null;
	is_secret: boolean;
	/** Also passed to git app builds. */
	build: boolean;
}

export interface Volume {
	id: string;
	name: string;
	mount_path: string;
}

export interface Deployment {
	id: string;
	app_id: string;
	commit_sha: string | null;
	image_ref: string | null;
	status: DeployStatus;
	started_at: string;
	finished_at: string | null;
}

export interface AppDetail extends App {
	/** <name>.<root_domain>, when a root domain is set and nothing else claims it. */
	default_domain: string | null;
	domains: Domain[];
	env: EnvVar[];
	volumes: Volume[];
	deployments: Deployment[];
	redeploy_required?: boolean;
}

export interface ComposeService {
	name: string;
	container_name: string;
	image: string | null;
	environment: ComposeEnvironment[];
	volumes: string[];
	ports: string[];
	depends_on: string[];
	/** From mem_limit in the compose file, in MiB; null = unlimited. */
	memory_limit_mb: number | null;
	/** From cpus in the compose file; null = unlimited. */
	cpu_limit: number | null;
	present: boolean;
	running: boolean;
	restarting: boolean;
	restart_count: number;
	health: string | null;
	exposed: boolean;
}

export interface ComposeEnvironment {
	key: string;
	value: string | null;
}

export interface BlueprintParameter {
	key: string;
	default_value: string | null;
	description: string;
	secret: boolean;
	generate: boolean;
	/** No default: the deploy form must supply a value. */
	required: boolean;
	/** Defaults to the app's public URL, filled in at deploy time. */
	public_url: boolean;
}

export interface Blueprint {
	id: string;
	name: string;
	/** Databases, Apps or Admin tools. */
	category: string;
	description: string;
	/** Served publicly on the app's domain (web apps); databases stay internal. */
	expose: boolean;
	/** data:image/png;base64,... from the catalog. */
	logo: string | null;
	port: number;
	image: string;
	image_tag: string;
	parameters: BlueprintParameter[];
}

export interface BlueprintList {
	blueprints: Blueprint[];
	/** When the catalog was downloaded; null until the first download. */
	updated_at: string | null;
	/** Why the last refresh failed; the previous catalog is still listed. */
	error: string | null;
}

export interface BlueprintDeployed {
	app: { id: string; name: string };
	deployment_id: string;
	internal_host: string;
	/** Includes generated credentials; shown only in this response. */
	connection_string: string | null;
	/** Where an exposed app is served; null until a root domain is set. */
	url: string | null;
	/** Generated passwords and keys; shown only in this response. */
	generated: { key: string; value: string }[];
}

export interface S3Target {
	id: string;
	name: string;
	endpoint: string;
	bucket: string;
	region: string;
	last_test_at: string | null;
	last_test_ok: boolean | null;
	last_test_error: string | null;
}

export interface BackupRun {
	id: string;
	status: 'running' | 'succeeded' | 'failed';
	trigger: 'schedule' | 'manual';
	object_key: string | null;
	size_bytes: number | null;
	error: string | null;
	started_at: string;
	finished_at: string | null;
}

export interface JobRun {
	id: string;
	status: 'running' | 'succeeded' | 'failed';
	trigger: 'schedule' | 'manual';
	output: string | null;
	error: string | null;
	started_at: string;
	finished_at: string | null;
}

export interface Job {
	id: string;
	app_id: string;
	command: string;
	cron_expr: string;
	enabled: boolean;
	next_run_at: string | null;
	last_run: JobRun | null;
}

/** A command run once on demand in the app's active image. */
export interface CommandRun {
	id: string;
	app_id: string;
	command: string;
	status: 'running' | 'succeeded' | 'failed';
	output: string | null;
	error: string | null;
	started_at: string;
	finished_at: string | null;
}

export interface ContainerStats {
	id: string;
	name: string;
	/** Percent of one core; can exceed 100 on multi-core hosts. */
	cpu_percent: number;
	memory_bytes: number;
	/** The container's limit, or the host's memory when unlimited. */
	memory_limit_bytes: number;
}

export interface DiskUsage {
	images_bytes: number;
	images_reclaimable_bytes: number;
	containers_bytes: number;
	volumes_bytes: number;
	build_cache_bytes: number;
	filesystem_total_bytes: number;
	filesystem_free_bytes: number;
}

export interface PanelBackupRun {
	finished_at: string;
	ok: boolean;
	object_key: string | null;
	size_bytes: number | null;
	error: string | null;
}

export interface PanelBackupConfig {
	s3_target_id: string | null;
	cron_expr: string | null;
	retention_count: number;
	last_run: PanelBackupRun | null;
}

export interface BackupJob {
	id: string;
	app_id: string;
	s3_target_id: string;
	driver: 'postgres' | 'mysql' | 'volume';
	compose_service: string | null;
	volume_id: string | null;
	db_name: string | null;
	db_user: string | null;
	has_db_password: boolean;
	cron_expr: string;
	retention_count: number;
	enabled: boolean;
	next_run_at: string | null;
	last_run: BackupRun | null;
}

export interface NotificationTarget {
	id: string;
	kind: 'discord' | 'slack' | 'telegram' | 'generic';
	host: string;
	enabled: boolean;
}

export interface ApiToken {
	id: string;
	name: string;
	created_at: string;
}

export interface Registry {
	id: string;
	host: string;
	username: string;
	created_at: string;
}

export interface Settings {
	root_domain: string | null;
	panel_domain: string | null;
	acme_email: string | null;
}

/** A server-wide problem, shown as a banner until it is resolved. */
export interface Issue {
	kind: string;
	message: string;
	link: string;
}

export interface UpdateStatus {
	current: string;
	latest: string;
	update_available: boolean;
	installer_available: boolean;
	/** GitHub owner/name releases come from (forgenerd/forgenerd unless overridden). */
	repo: string;
	release_url: string;
	/** The installer set up the updater, so the panel can install `latest` itself. */
	self_update: boolean;
}

export interface UpdateProgress {
	state: 'idle' | 'pending' | 'running' | 'succeeded' | 'failed';
	/** Release tag being (or last) installed, e.g. v0.2.0. */
	version: string | null;
	/** Version of the panel that answered. */
	current: string;
	/** End of the updater's output; only set when the update failed. */
	log: string;
}

export interface CleanupConfig {
	cron_expr: string | null;
	keep_images: number;
}

export interface CleanupReport {
	removed_images: string[];
	reclaimed_bytes: number;
	errors: string[];
}

export interface CertStatus {
	hostname: string;
	state: 'issued' | 'local_ca' | 'expired' | 'pending' | 'error';
	issuer: string | null;
	not_after: string | null;
	detail: string | null;
}
