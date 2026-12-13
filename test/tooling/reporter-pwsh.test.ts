// The PowerShell the reporter's hook and service are started with
// (hub-reporter.ps1, Get-PwshPath): with Homebrew's, its launcher, never the
// program behind it, which can't find .NET alone. Needs pwsh, like the parity
// tests; CI always has it, so it never skips there.
import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { describe, expect, it } from 'vitest';

const SCRIPT = join(import.meta.dirname, '../../web/public/reporter/hub-reporter.ps1');

function run(command: string): string {
  return execFileSync('pwsh', ['-NoProfile', '-Command', command], { encoding: 'utf8', stdio: 'pipe' }).trim();
}

function hasPwsh(): boolean {
  try {
    run('1');
    return true;
  } catch {
    return false;
  }
}

const pwsh = hasPwsh();
if (!pwsh && process.env.CI) throw new Error('pwsh is required for the reporter test in CI');

const quoted = (text: string) => `'${text.replaceAll("'", "''")}'`;

/** Runs a command with the script's functions defined, and nothing else of it run. */
function withFunctions(names: string[], command: string): string {
  const load = `
    $ast = [System.Management.Automation.Language.Parser]::ParseFile(${quoted(SCRIPT)}, [ref]$null, [ref]$null)
    foreach ($name in ${names.map(quoted).join(', ')}) {
      $found = $ast.Find({ param($n) $n -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq $name }, $true)
      Invoke-Expression $found.Extent.Text
    }`;
  return run(`$ErrorActionPreference = 'Stop'\n${load}\n${command}`);
}

const pwshPath = (running: string) => withFunctions(['Get-PwshPath'], `Get-PwshPath ${quoted(running)}`);

/** A Homebrew folder with a PowerShell running from it, and its launcher unless left out. */
function homebrew(formula: string, { launcher = true } = {}) {
  const prefix = mkdtempSync(join(tmpdir(), 'hub-brew-'));
  const path = join(prefix, 'opt', formula, 'bin/pwsh');
  if (launcher) {
    mkdirSync(dirname(path), { recursive: true });
    writeFileSync(path, '');
  }
  return { running: join(prefix, 'Cellar', formula, '7.7.0/libexec/pwsh'), launcher: path };
}

describe.skipIf(!pwsh)('the PowerShell the reporter starts with', { timeout: 60_000 }, () => {
  it("is Homebrew's launcher, at a path with no version", () => {
    const brew = homebrew('powershell');
    expect(pwshPath(brew.running)).toBe(brew.launcher);
  });

  it('is the one of the same formula', () => {
    const brew = homebrew('powershell@7.4');
    expect(pwshPath(brew.running)).toBe(brew.launcher);
  });

  it('is the running one when Homebrew has no launcher', () => {
    const brew = homebrew('powershell', { launcher: false });
    expect(pwshPath(brew.running)).toBe(brew.running);
  });

  it.each(['/usr/local/microsoft/powershell/7/pwsh', '/opt/microsoft/powershell/7/pwsh', '/snap/powershell/1/pwsh'])(
    'is the running one anywhere else: %s',
    (path) => {
      expect(pwshPath(path)).toBe(path);
    },
  );

  it("is in the hook's command", () => {
    const command = withFunctions(
      ['Get-HookCommand'],
      `function Get-PwshPath { '/a/launcher' }
       $OnWindows = $false; $Installed = '/a/hub-reporter.ps1'
       Get-HookCommand`,
    );
    expect(command).toBe('"/a/launcher" -NoProfile -File "/a/hub-reporter.ps1" -Hook');
  });

  it("is never the running program's path taken as it is", () => {
    const uses = readFileSync(SCRIPT, 'utf8').split('(Get-Process -Id $PID).Path').length - 1;
    expect(uses).toBe(1);
  });
});

/** A checkout with one worktree, as git lays them out, without git: the hook reads only files. */
function checkout(mainBranch: string, worktreeBranch: string) {
  const root = mkdtempSync(join(tmpdir(), 'hub-private-'));
  const repo = join(root, 'aurora');
  const gitDir = join(repo, '.git');
  const tree = join(root, 'work', 'chat-fix');
  const treeGit = join(gitDir, 'worktrees', 'chat-fix');
  mkdirSync(treeGit, { recursive: true });
  mkdirSync(join(tree, 'src'), { recursive: true });
  writeFileSync(join(gitDir, 'HEAD'), `ref: refs/heads/${mainBranch}\n`);
  writeFileSync(join(treeGit, 'HEAD'), `ref: refs/heads/${worktreeBranch}\n`);
  writeFileSync(join(tree, '.git'), `gitdir: ${treeGit}\n`);
  return { repo, tree };
}

const config = (repo: string, extra = '') => `([pscustomobject]@{ repo = ${quoted(repo)}${extra} })`;
const privateFunctions = ['Test-BranchPattern', 'Test-Private', 'Get-HeadBranch'];

describe.skipIf(!pwsh)('private work the reporter keeps off the Hub', { timeout: 60_000 }, () => {
  const matches = (branch: string, pattern: string) =>
    withFunctions(['Test-BranchPattern'], `Test-BranchPattern ${quoted(branch)} ${quoted(pattern)}`);

  it.each([
    ['notes/chat', 'notes/*', 'True'],
    ['notes/deep/chat', 'notes/*', 'True'],
    ['mine', 'mine', 'True'],
    ['v1', 'v?', 'True'],
    ['feat/notes/chat', 'notes/*', 'False'],
    ['Notes/chat', 'notes/*', 'False'],
    ['mine-too', 'mine', 'False'],
    ['v1x2', 'v1.2', 'False'],
    ['v12', 'v?', 'False'],
  ])('reads %s against the pattern %s: %s', (branch, pattern, expected) => {
    expect(matches(branch, pattern)).toBe(expected);
  });

  it('is a branch matching a pattern, or a folder holding a listed path, committed or not', () => {
    const { tree } = checkout('main', 'feat/chat-fix');
    writeFileSync(join(tree, 'MINE.md'), '');
    const test = (extra: string, branch: string) =>
      withFunctions(privateFunctions, `Test-Private ${config(tree, extra)} ${quoted(tree)} ${quoted(branch)}`);
    expect(test('', 'feat/chat-fix')).toBe('False');
    expect(test(`; privateBranches = @('notes/*')`, 'feat/chat-fix')).toBe('False');
    expect(test(`; privateBranches = @('notes/*', 'feat/*')`, 'feat/chat-fix')).toBe('True');
    expect(test(`; privatePaths = @('NOTES.md')`, 'feat/chat-fix')).toBe('False');
    expect(test(`; privatePaths = @('MINE.md')`, 'feat/chat-fix')).toBe('True');
    expect(test(`; privatePaths = @('src')`, 'feat/chat-fix')).toBe('True');
  });

  it('is no place for the hook: its sessions are neither kept nor sent', () => {
    const place = (main: string, branch: string, extra: string, cwd: 'repo' | 'tree') => {
      const c = checkout(main, branch);
      const at = cwd === 'repo' ? c.repo : join(c.tree, 'src');
      return withFunctions(
        ['Find-Place', ...privateFunctions],
        `$p = Find-Place ${quoted(at)} ${config(c.repo, extra)}; if ($null -eq $p) { 'null' } else { "[$p]" }`,
      );
    };
    const rule = `; privateBranches = @('notes/*')`;
    expect(place('main', 'feat/chat-fix', rule, 'tree')).toBe('[chat-fix]');
    expect(place('main', 'notes/chat-fix', rule, 'tree')).toBe('null');
    expect(place('main', 'feat/chat-fix', rule, 'repo')).toBe('[]');
    expect(place('notes/all', 'feat/chat-fix', rule, 'repo')).toBe('null');
    expect(place('main', 'feat/chat-fix', `; privatePaths = @('src')`, 'tree')).toBe('null');
  });

  it("sends neither a private task nor a private checkout's sessions", () => {
    const c = checkout('notes/all', 'feat/chat-fix');
    const report = withFunctions(
      ['Get-Report', ...privateFunctions],
      `$Version = '10'; $MaxTasks = 100
       function Write-Log { }
       function Get-ExpectedRepo { 'Aurora-Viewer/Aurora-Viewer' }
       function Test-Checkout { $true }
       function Get-Worktrees {
         , @(@{ Path = ${quoted(c.tree)}; Branch = 'feat/chat-fix' }, @{ Path = ${quoted(c.tree)}; Branch = 'notes/idea' })
       }
       function Get-TaskInfo($w) { [ordered]@{ name = $w.Branch } }
       function Get-Sessions {
         @{ '' = @([ordered]@{ id = 'main' }); 'feat/chat-fix' = @([ordered]@{ id = 'fix' }); 'notes/idea' = @([ordered]@{ id = 'idea' }) }
       }
       $r = Get-Report ([ordered]@{ repo = ${quoted(c.repo)}; machine = 'pc'; privateBranches = @('notes/*') })
       $r | ConvertTo-Json -Depth 5 -Compress`,
    );
    const json = JSON.parse(report);
    expect(json.tasks.map((t: { name: string }) => t.name)).toEqual(['feat/chat-fix']);
    expect(json.tasks[0].sessions.map((s: { id: string }) => s.id)).toEqual(['fix']);
    expect(json.sessions).toEqual([]);
  });
});
