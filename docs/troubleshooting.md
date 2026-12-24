# Troubleshooting

## License Issues

### "configured but requires wshm Pro" (exports, vault)

Only three features check the license: exports, `vault()` placeholders and hosted diagram pages. Everything else, in `wshm` and in `wshm-pro`, runs without one.

```bash
# Check your license status
wshm login --license

# Or set via environment
export WSHM_LICENSE_KEY=WSHM-XXXX-XXXX-XXXX
```

### "License validation failed"

- Check your internet connection (first activation requires API call)
- Verify the key is correct (starts with `WSHM-`)
- Check if the license has expired
- Check if you've exceeded max activations (default: 3 machines)

### "Cannot reach license server"

wshm validates licenses offline after initial activation. If `~/.wshm/license.jwt` exists and hasn't expired, no network call is needed.

```bash
# Check if JWT exists
cat ~/.wshm/license.jwt | head -c 50
```

### Vault placeholder not resolving

1. Check vault config is present in `.wshm/config.toml`:
   ```toml
   [vault]
   provider = "hashicorp"
   address = "https://vault.company.com"
   ```
2. Check auth environment variables are set (e.g. `VAULT_TOKEN`)
3. Test vault access directly:
   ```bash
   vault kv get secret/wshm
   ```
4. Check wshm was compiled with the right feature flag:
   ```bash
   wshm --version  # should show vault-hashicorp in features
   ```

## GitHub Issues

### "Rate limit exceeded"

wshm uses ETags and conditional requests to minimize API calls. If you hit rate limits:

```bash
# Check remaining rate limit
curl -H "Authorization: Bearer $GITHUB_TOKEN" https://api.github.com/rate_limit

# Use offline mode while waiting
wshm run --offline
```

### "No issues/PRs found"

```bash
# Force a full sync
wshm sync

# Check the cache
wshm --json | jq
```

### "Authentication error"

```bash
# Verify your token
echo $GITHUB_TOKEN

# Or login interactively
wshm login
```

## AI Provider Issues

### "AI request failed"

```bash
# Check your API key is set
echo $ANTHROPIC_API_KEY

# Test with verbose output
wshm triage --issue 1 -v
```

### "Timeout on AI call"

Large PRs or complex issues may take longer. The default timeout is 300 seconds (`[ai] timeout_secs`). For very large diffs, wshm splits the review per-file.

### Using a different provider

```toml
[ai]
provider = "openai"
# Or local:
# provider = "ollama"
# model = "qwen3-coder"
```

`wshm models --providers` lists the providers, `wshm models` the models of the
one you use.

### "is not in the model list"

The provider no longer serves the model of your config. Take one of the names
given in the warning, or a pattern such as `claude-sonnet-*`. See
[AI providers and models](configuration.md#ai-providers-and-models).

### "key_env: ... may be another secret"

Your repository config names a key wshm does not know. Rename it `WSHM_AI_...`,
or declare its name in `~/.wshm/global.toml`. See
[API keys](configuration.md#api-keys).

### "The key of ... is not sent to ..."

`base_url` points to a host the provider does not own. If you trust this host,
add the `allowed_hosts` line given in the error to `global.toml`, then restart
the daemon. See [API keys](configuration.md#api-keys).

## Database Issues

### "Database is locked"

SQLite only allows one writer at a time. If you're running multiple wshm processes:

```bash
# Use PostgreSQL for concurrent access
[database]
provider = "postgresql"
uri = "postgres://user:pass@localhost/wshm"
```

### Corrupted state.db

```bash
# Restore a backup
wshm restore .wshm/backup-2026-04-22_143000.tar.gz --force

# Without a backup: stop the daemon, delete the three files and re-sync
rm -f .wshm/state.db .wshm/state.db-wal .wshm/state.db-shm
wshm sync
```

## Daemon Issues

### "Address already in use"

```bash
# Check what's using the port
lsof -i :3000

# Use a different port
[daemon]
bind = "127.0.0.1:3001"
```

### Webhooks not received

1. Check the webhook URL is publicly accessible
2. Verify the webhook secret matches:
   ```toml
   [daemon]
   webhook_secret = "same-as-github"
   ```
3. Check GitHub webhook delivery log: Repo Settings > Webhooks > Recent Deliveries
4. Check daemon logs:
   ```bash
   journalctl -u wshm -f
   ```

### Web dashboard shows "Unauthorized"

```toml
[web]
username = "admin"
password = "your-password"
```

If you forgot the password, check `.wshm/credentials` or remove the `[web]` password line to disable auth.

## Common Errors

| Error | Cause | Fix |
|-------|-------|-----|
| `No .wshm/config.toml found` | Not initialized | `wshm config init` |
| `GITHUB_TOKEN not set` | Missing token | `export GITHUB_TOKEN=ghp_xxx` |
| `... configured but requires wshm Pro` | Enterprise feature (exports, vault) without license | `wshm-pro login --license` |
| `Sync failed: 401` | Invalid GitHub token | Check/regenerate token |
| `AI error: 429` | Rate limited | Wait or switch provider |
| `Database locked` | Concurrent access | Run one process per SQLite file (PostgreSQL multi-pod is Enterprise) |

## Getting Help

- GitHub Issues: https://github.com/wshm-dev/wshm/issues
- Documentation: https://wshm.dev/docs
- Email: contact@wshm.dev
