#Requires -Version 5.1
<#
.SYNOPSIS
  `#2961` 项① 衍生的本地玩家残影重绘**实机**判据（2026-12-02 按原版语义校准）：
  只读探针 `mount_layer_probe`（方法名为历史保留）。

.DESCRIPTION
  原版语义（`Client/MirScenes/GameScene.cs:10943-10976` `DrawObjects()` 末尾）：画完本帧所有物件后
  `DXManager.SetOpacity(0.4F)`，**无条件** `DrawBody()` → `DrawHead()` → `DrawWings()` 再画一遍
  本地玩家；`//MapObject.User.DrawMount();` 那一行原版已注释，武器也不重画。所以站在屋檐/树后
  被挡住时仍能看见自己，且平时也一直有这层 0.4 的残影。

  本端实现是"残影副本"（`update_local_ghost`：每帧把 `GhostLayer` 置 Visible、镜像对应
  `SpriteLayer` 的当前帧图、alpha 取 `GHOST_ALPHA=0.4`），覆盖层为护甲/发型/翅膀三层。
  判据因此落在两条：
    J1 无条件重绘：护甲/发型 ghost 必须存在且 `visible == true`（有翅膀时含 CHumEffect）；
       **同状态连读两次必须一致**＝仪器自检（探针内部按字符串排序保证确定性）；
    J2 半透明一致：**每个可见 ghost 层的 alpha 必须 == `csharp_ghost_alpha`(=0.4)**。

  阳性对照（实做）：把 `GHOST_ALPHA` 写回 1.0 → 单测
  `ghost_tests::ghost_redraw_is_unconditional_local_only` 立即红；本夹具在实机上表现为 J2 失败。

  已知边界（如实记）：坐骑/武器**不参与**残影重绘（原版如此），因此不再断言坐骑 ghost；
  mock 进场点是否被遮挡与本判据无关（无条件重绘）。

.EXAMPLE
  pwsh tools/acceptance/l5y_mount_ghost.ps1
#>
param(
    [string]$ClientExe = '',
    [string]$Worktree = '',
    [int]$ControlPort = 9071,
    [int]$TimeoutSec = 60,
    [string]$Tag = 'mountghost'
)
$ErrorActionPreference = 'Continue'
$env:PATH = 'D:\toolchains\msys64\ucrt64\bin;D:\toolchains\libpinyin-install\bin;' + $env:PATH
$env:LIBPINYIN_DIR = 'D:/toolchains/libpinyin-install'
if (-not $Worktree) { $Worktree = (Resolve-Path "$PSScriptRoot\..\..").Path }
if (-not $ClientExe) { $ClientExe = Join-Path $Worktree 'Client-Bevy\target\debug\client_bevy.exe' }
$root = 'C:\Users\gxh\AppData\Local\Temp\orig-csharp-ab'
New-Item -ItemType Directory -Force -Path $root | Out-Null
$exe = Join-Path $root "$Tag`_client.exe"
. "$PSScriptRoot\build_stamp.ps1"   # 构建戳前置：不许对着旧产物下结论（见 LESSON_运行目标分支e2e前需重建二进制）
Assert-ClientBuildStamp -Exe $ClientExe -Worktree $Worktree -ScriptName 'l5y_mount_ghost'
$json = Join-Path $PSScriptRoot 'l5y_mount_ghost_results.json'

# 实机资源串行（与其它实机夹具共用同一把锁）
. "$PSScriptRoot\e2e_lock.ps1"
if (-not (Enter-E2eLock -ScriptName 'l5y_mount_ghost' -TimeoutSec 900)) {
    Write-Host 'FAIL(2): 等 e2e 锁超时'
    exit 2
}

function Rpc([string]$m, [hashtable]$q = @{}) {
    try {
        $c = New-Object Net.Sockets.TcpClient
        $c.ReceiveTimeout = 2000; $c.SendTimeout = 2000
        $c.Connect('127.0.0.1', $ControlPort)
        $s = $c.GetStream(); $s.ReadTimeout = 2000
        $b = [Text.Encoding]::UTF8.GetBytes((@{ jsonrpc = '2.0'; id = 1; method = $m; params = $q } | ConvertTo-Json -Compress -Depth 5) + "`n")
        $s.Write($b, 0, $b.Length); $s.Flush()
        $r = New-Object IO.StreamReader($s); $line = $r.ReadLine(); $c.Close()
        if (-not $line) { return $null }
        ($line | ConvertFrom-Json).result
    } catch { return $null }
}

if (-not (Test-Path $ClientExe)) { Write-Host "FAIL(2): 缺少客户端产物 $ClientExe"; Exit-E2eLock; exit 2 }
Get-CimInstance Win32_Process -Filter "Name='$Tag`_client.exe'" -EA SilentlyContinue |
    ForEach-Object { Stop-Process -Id $_.ProcessId -Force -EA SilentlyContinue }
Copy-Item -LiteralPath $ClientExe -Destination $exe -Force
$err = Join-Path $root "$Tag.err"
$proc = Start-Process -FilePath $exe -WorkingDirectory 'E:\Users\gxh\Documents\GitHub\Crystal' -PassThru `
    -ArgumentList '--auto-enter', '--e2e-user', 'test', '--e2e-pass', '123456', '--control-port', "$ControlPort" `
    -RedirectStandardOutput (Join-Path $root "$Tag.log") -RedirectStandardError $err

$fail = @()
try {
    $st = $null
    for ($i = 1; $i -le $TimeoutSec; $i++) {
        Start-Sleep 1
        $st = Rpc 'state'
        if ($st -and $null -ne $st.tile_x) { break }
        if (-not (Get-Process -Id $proc.Id -EA SilentlyContinue)) { break }
    }
    if (-not $st -or $null -eq $st.tile_x) {
        Write-Host ("FAIL(2): 未进场（看 {0}）" -f $err)
        $fail += 'not_entered_game'
    } else {
        Write-Host ("进场 map={0} tile=({1},{2})" -f $st.map, $st.tile_x, $st.tile_y)
        $p1 = Rpc 'mount_layer_probe'
        $p2 = Rpc 'mount_layer_probe'
        $j1 = ($p1 | ConvertTo-Json -Compress -Depth 6)
        $j2 = ($p2 | ConvertTo-Json -Compress -Depth 6)
        Write-Host ("[J0 仪器自检] 同状态连读两次一致：{0}" -f ($j1 -eq $j2))
        if ($j1 -ne $j2) { $fail += '仪器自检失败：同状态两次读数不一致' }
        Write-Host ("读数：{0}" -f $j1)
        if ($null -eq $p1 -or -not $p1.ok) {
            $fail += 'mount_layer_probe 不可用（未编译进二进制？）'
        } else {
            $expect = [double]$p1.csharp_ghost_alpha
            $ghosts = @($p1.layers | Where-Object { $_.is_ghost })
            $visibleGhosts = @($ghosts | Where-Object { $_.visible })
            if ($visibleGhosts.Count -eq 0) { $fail += 'J1: 没有任何可见 ghost 层（无条件重绘应始终可见）' }
            foreach ($need in @('CArmours', 'CHair')) {
                if (-not ($visibleGhosts | Where-Object { $_.lib -eq $need })) {
                    $fail += ("J1: 缺少可见的 {0} ghost 层" -f $need)
                }
            }
            foreach ($g in $visibleGhosts) {
                if ([math]::Abs([double]$g.alpha - $expect) -gt 0.001) {
                    $fail += ("J2: ghost({0}) alpha={1} ≠ 原版 {2}" -f $g.lib, $g.alpha, $expect)
                }
            }
            $mountGhosts = @($ghosts | Where-Object { $_.is_mount })
            if ($mountGhosts.Count -gt 0) {
                $fail += ("J1: 坐骑不应有 ghost 残影层（原版重绘不含坐骑），实际 {0} 层" -f $mountGhosts.Count)
            }
            Write-Host ("可见 ghost 层：{0}" -f (($visibleGhosts | ForEach-Object { "$($_.lib) alpha=$($_.alpha)" }) -join '; '))
        }
    }
} finally {
    Stop-Process -Id $proc.Id -Force -EA SilentlyContinue
    Exit-E2eLock
}

$result = [ordered]@{
    ok      = ($fail.Count -eq 0)
    tag     = $Tag
    failures = $fail
}
$result | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $json -Encoding UTF8
Write-Host ("结论 JSON: " + $json)
if ($fail.Count -gt 0) {
    Write-Host ('FAIL(1): ' + ($fail -join '; '))
    exit 1
}
Write-Host '=== 全部 PASS ==='
exit 0