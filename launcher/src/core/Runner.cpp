#include "Runner.h"

#include "Paths.h"

#ifdef Q_OS_WIN
#include <windows.h>
#endif

#include <QDir>
#include <QFile>
#include <QFileInfo>
#include <QSaveFile>
#include <QThread>
#include <QUrl>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QRegularExpression>

QString RunnerSpec::pinnedVersion() const
{
    if (isLocal())
        return QStringLiteral("local");
    if (install == Install::ReleaseAsset)
        return releaseTag;
    if (buildsFromArchive())
        return releaseTag;
    if (install == Install::BuildFromSource)
        return custom ? commit : commit.left(7);
    return {};
}

QStringList RunnerSpec::requiredTools() const
{
    QStringList out = toolchains;
    const auto add = [&out](const QString& tool) {
        if (!tool.isEmpty() && !out.contains(tool))
            out << tool;
    };
    for (const QStringList& step : buildSteps) {
        if (step.isEmpty())
            continue;
        const QString program = QFileInfo(step.first()).fileName().toLower();
        if (program == QLatin1String("cargo") || program == QLatin1String("rustc")) {
            add(QStringLiteral("rust"));
        } else if (program == QLatin1String("cmake")) {
            add(QStringLiteral("cmake"));
            // a cmake build runs the generator it was configured with; the launcher's builds are Ninja ones
            for (const QString& arg : step) {
                if (arg.contains(QLatin1String("ninja"), Qt::CaseInsensitive))
                    add(QStringLiteral("ninja"));
            }
        } else if (program == QLatin1String("ninja")) {
            add(QStringLiteral("ninja"));
        } else if (program == QLatin1String("git")) {
            add(QStringLiteral("git"));
        } else if (program.startsWith(QLatin1String("msbuild")) || program == QLatin1String("cl") || program == QLatin1String("link")) {
            add(QStringLiteral("msvc"));
        }
    }
    return out;
}

QString RunnerSpec::precacheUnsupportedReason() const
{
    return QStringLiteral("%1 has no shader pre-cache; it builds what it needs while the game runs.").arg(name);
}

QString RunnerSpec::runtimeProblem() const
{
    if (runtimeFile.isEmpty() || !Runners::onWindows10())
        return {};
    const QString path = QDir(installDir()).filePath(runtimeFile);
    if (QFileInfo::exists(path))
        return {};
    return QStringLiteral("%1 cannot start on Windows 10 without %2 beside it, and that file is not there. %3")
        .arg(name, QDir::toNativeSeparators(path), runtimeHint);
}

bool RunnerSpec::isPinned() const
{
#ifndef Q_OS_WIN
    if (windowsOnly)
        return false;
#endif
    switch (install) {
    case Install::BuiltIn: return true;
    case Install::ReleaseAsset: return !releaseTag.isEmpty() && !assetName.isEmpty() && assetSha256.size() == 64;
    case Install::BuildFromSource:
        if (!localSource.isEmpty())
            return true;
        return buildsFromArchive() ? !releaseTag.isEmpty() && !assetName.isEmpty() && !assetUrl.isEmpty() && assetSha256.size() == 64
                                   : commit.size() == 40;
    }
    return false;
}

QString RunnerSpec::repoUrl() const
{
    QString root = forge.isEmpty() ? QStringLiteral("https://github.com") : forge;
    while (root.endsWith(QLatin1Char('/')))
        root.chop(1);
    return root + QLatin1Char('/') + repo;
}

QString RunnerSpec::forgeName() const { return forge.isEmpty() ? QStringLiteral("GitHub") : QUrl(forge).host(); }

QString RunnerSpec::downloadUrl() const
{
    if (!assetUrl.isEmpty())
        return QString(assetUrl).replace(QLatin1String("{tag}"), releaseTag);
    // Gitea and Forgejo serve release assets at the same path GitHub does
    return QStringLiteral("%1/releases/download/%2/%3").arg(repoUrl(), releaseTag, assetName);
}

QString RunnerSpec::sourceLabel() const
{
    if (isLocal())
        return QDir::toNativeSeparators(localSource);
    const QUrl url(repo.isEmpty() ? downloadUrl() : repoUrl());
    return url.host() + url.path();
}

QString RunnerSpec::dataDir() const { return Paths::runnerDir(id); }
QString RunnerSpec::installDir() const
{
    return QDir(dataDir()).filePath(install == Install::BuildFromSource ? QStringLiteral("bin") : QStringLiteral("app"));
}

QString RunnerSpec::checkoutDir() const { return QDir(dataDir()).filePath(QStringLiteral("s")); }
QString RunnerSpec::targetDir() const { return QDir(dataDir()).filePath(QStringLiteral("t")); }

QList<QPair<QString, QString>> RunnerSpec::tokens(const QString& gameDir, const QString& gameExe, const QString& titleId,
                                                  const QString& deviceType, quintptr hostHwnd) const
{
    const auto native = [](const QString& path) { return QDir::toNativeSeparators(path); };
    return {{QStringLiteral("gameDir"), native(gameDir)},
            {QStringLiteral("gameExe"), native(gameExe)},
            {QStringLiteral("gameExeDir"), gameExe.isEmpty() ? QString() : native(QFileInfo(gameExe).absolutePath())},
            {QStringLiteral("titleId"), titleId},
            {QStringLiteral("console"), deviceType == QLatin1String("anaconda") ? QStringLiteral("series-x") : QStringLiteral("series-s")},
            {QStringLiteral("consoleType"), deviceType == QLatin1String("anaconda") ? QStringLiteral("anaconda") : QStringLiteral("lockhart")},
            {QStringLiteral("consoleModel"), deviceType == QLatin1String("anaconda") ? QStringLiteral("series_x") : QStringLiteral("series_s")},
            {QStringLiteral("seriesS"), deviceType == QLatin1String("anaconda") ? QString() : QStringLiteral("--series-s")},
            {QStringLiteral("runnerDir"), native(dataDir())},
            {QStringLiteral("installDir"), native(installDir())},
            {QStringLiteral("cacheDir"), native(resolvedCacheDir())},
            {QStringLiteral("jobs"), QString::number(qMax(1, QThread::idealThreadCount()))},
            {QStringLiteral("hostHwnd"), QStringLiteral("0x%1").arg(hostHwnd, 0, 16)}};
}

QString RunnerSpec::resolvedCacheDir() const
{
    if (cacheDir.isEmpty())
        return {};
    const QString d = QDir::cleanPath(expand(cacheDir, {{QStringLiteral("runnerDir"), dataDir()}, {QStringLiteral("installDir"), installDir()}}));
    return QDir::isAbsolutePath(d) ? d : QDir(Paths::localAppDataDir()).filePath(d);
}

QString RunnerSpec::settingValue(const Setting& setting, const QVariantMap& overrides)
{
    const QString value = overrides.value(setting.key).toString();
    // only what the runner declares: a stale or hand-edited choice is the runner's own default
    return setting.values.contains(value) ? value : QString();
}

QList<QPair<QString, QString>> RunnerSpec::settingEnvironment(const QVariantMap& overrides) const
{
    QList<QPair<QString, QString>> out;
    for (const Setting& s : settings) {
        const QString value = settingValue(s, overrides);
        if (!s.variable.isEmpty() && !value.isEmpty())
            out << qMakePair(s.variable, value);
    }
    return out;
}

QStringList RunnerSpec::runArguments(const QList<QPair<QString, QString>>& tokens, const QHash<QString, bool>& choices, const QVariantMap& overrides) const
{
    QStringList out = expand(launchArgs, tokens);
    for (const Option& o : options)
        out << expand(optionOn(o, choices) ? o.arguments : o.offArguments, tokens);
    for (const Setting& s : settings) {
        const QString value = settingValue(s, overrides);
        if (s.arguments.isEmpty() || value.isEmpty())
            continue;
        QList<QPair<QString, QString>> values = tokens;
        values << qMakePair(QStringLiteral("value"), value);
        out << expand(s.arguments, values);
    }
    return out;
}

QProcessEnvironment RunnerSpec::processEnvironment(const QList<QPair<QString, QString>>& values, const QHash<QString, bool>& choices,
                                                   bool prepareDirectories, const QVariantMap& overrides) const
{
    QProcessEnvironment env = QProcessEnvironment::systemEnvironment();
    for (const QString& name : clearEnvironment)
        env.remove(name);
    // what an option or a setting sets is the launcher's to choose: off, or at its default, a value
    // inherited from the launcher's own environment would otherwise still reach the runner
    for (const Option& o : options) {
        for (const auto& [name, value] : o.environment)
            env.remove(name);
    }
    for (const Setting& setting : settings) {
        if (!setting.variable.isEmpty())
            env.remove(setting.variable);
    }
    QList<QPair<QString, QString>> all = environment;
    for (const Option& o : options) {
        if (optionOn(o, choices))
            all += o.environment;
    }
    all += settingEnvironment(overrides);
    bool victory = executable.startsWith(QLatin1String("victory"), Qt::CaseInsensitive)
                   || this->name.contains(QStringLiteral("VIctory"), Qt::CaseInsensitive);
    for (const auto& [name, value] : all) {
        const QString v = expand(value, values);
        env.insert(name, v);
        if (prepareDirectories && !v.isEmpty() && name.endsWith(QLatin1String("_DIR")))
            QDir().mkpath(v);
        victory = victory || name.startsWith(QLatin1String("VICTORY_"));
    }
    // The launcher's Warm-up page owns cache building and its progress. Do not let VIctory's
    // first-start frame-generation preload hide the same work inside Play, even if the user's
    // inherited environment or a future runner setting asks for it.
    if (victory)
        env.insert(QStringLiteral("VICTORY_WARMUP_RESTART"), QStringLiteral("0"));
    return env;
}

QString RunnerSpec::renamedSettings(const QString& text, const QString& oldPrefix, const QString& newPrefix)
{
    QStringList lines = text.split(QLatin1Char('\n'));
    for (QString& line : lines) {
        qsizetype indent = 0;
        while (indent < line.size() && line.at(indent).isSpace())
            ++indent;
        if (QStringView(line).mid(indent).startsWith(oldPrefix))
            line.replace(indent, oldPrefix.size(), newPrefix);
    }
    return lines.join(QLatin1Char('\n'));
}

QString RunnerSpec::writeConfig(const QList<QPair<QString, QString>>& values) const
{
    for (const SettingsCarry& carry : carrySettings) {
        const QString to = QDir(dataDir()).filePath(carry.toFile);
        const QString from = QDir(Paths::runnerDir(carry.fromRunner)).filePath(carry.fromFile);
        if (QFileInfo::exists(to) || !QFileInfo::exists(from))
            continue;
        QFile in(from);
        if (!in.open(QIODevice::ReadOnly))
            continue; // the other runner's file is a convenience, never a reason to refuse a run
        const QString text = renamedSettings(QString::fromUtf8(in.readAll()), carry.oldPrefix, carry.newPrefix);
        QDir().mkpath(QFileInfo(to).absolutePath());
        QSaveFile out(to);
        if (!out.open(QIODevice::WriteOnly) || out.write(text.toUtf8()) < 0 || !out.commit())
            return QStringLiteral("XSEmu Launcher could not write %1: %2").arg(QDir::toNativeSeparators(to), out.errorString());
    }
    if (configFile.isEmpty())
        return {};
    const auto quoted = [](QString s) {
        s.replace(QLatin1Char('\\'), QLatin1String("\\\\")).replace(QLatin1Char('"'), QLatin1String("\\\""));
        return QLatin1Char('"') + s + QLatin1Char('"');
    };
    QString text = QStringLiteral("# Written by XSEmu Launcher before every run and pre-cache of %1; changes here are replaced.\n[paths]\n").arg(name);
    for (const ConfigPath& p : configPaths) {
        const QString value = expand(p.value, values);
        if (value.isEmpty())
            continue;
        const QString path = QDir::toNativeSeparators(QDir::cleanPath(value));
        if (p.create && !QDir().mkpath(path))
            return QStringLiteral("XSEmu Launcher could not create %1.").arg(path);
        text += p.key + QStringLiteral(" = ") + quoted(path) + QLatin1Char('\n');
    }
    const QString file = QDir::cleanPath(expand(configFile, values));
    QDir().mkpath(QFileInfo(file).absolutePath());
    QSaveFile f(file);
    if (!f.open(QIODevice::WriteOnly) || f.write(text.toUtf8()) < 0 || !f.commit())
        return QStringLiteral("XSEmu Launcher could not write %1: %2").arg(QDir::toNativeSeparators(file), f.errorString());
    return {};
}

QString RunnerSpec::cloneUrl() const
{
    if (repo.contains(QLatin1String("://")) || QDir::isAbsolutePath(repo))
        return repo; // a feed may point at a local repository
    return repoUrl() + QStringLiteral(".git");
}

QStringList RunnerSpec::fetchUrls() const { return remotes.isEmpty() ? QStringList{cloneUrl()} : remotes; }

QString RunnerSpec::expand(const QString& arg, const QList<QPair<QString, QString>>& values)
{
    QString a = arg;
    for (const auto& [key, value] : values)
        a.replace(QLatin1Char('{') + key + QLatin1Char('}'), value);
    return a;
}

QStringList RunnerSpec::expand(const QStringList& args, const QList<QPair<QString, QString>>& values)
{
    QStringList out;
    out.reserve(args.size());
    for (const QString& a : args) {
        const QString value = expand(a, values);
        if (!value.isEmpty())
            out << value;
    }
    return out;
}

namespace Runners {

namespace {

QList<RunnerSpec> build()
{
    QList<RunnerSpec> list;

    // The protocol Core: a program that speaks the launcher's own protocol (run, --control-pipe,
    // --progress-json) and runs inside the in-game view. Players never see it: it is in the list only
    // while XSEMU_EMULATOR names its program, which is how the launcher's tests and a Core in
    // development reach it.
    if (!qEnvironmentVariable("XSEMU_EMULATOR").trimmed().isEmpty()) {
        RunnerSpec core;
        core.id = QLatin1String(kProtocolCore);
        core.name = QStringLiteral("XSEmu Core (development)");
        core.summary = QStringLiteral("The program XSEMU_EMULATOR names, run through the launcher's protocol.");
        core.repo = QStringLiteral("zortos293/xsemu");
        core.licence = QStringLiteral("GPL-3.0-or-later");
        core.install = RunnerSpec::Install::BuiltIn;
        core.precacheMethod = QStringLiteral("Built-in warm-up");
        core.stop = RunnerSpec::Stop::ControlPipe;
        core.embed = RunnerSpec::Embed::HostHandle;
        core.canPause = true;
        core.canOverlay = true;
        list << core;
    }

    // Third-party runners, read from each repository at the pinned commit or release. Both VIctory
    // forks publish no releases: they are built on this PC from the pinned commit (we never
    // redistribute builds). Neither may be reparented: the game's top-level window lives on its game
    // thread, which stalls for seconds, and keyboard input is gated on it being the foreground window.
    // Both read [paths] from VICTORY_CONFIG and stop when it names a file that is not there, and both
    // refuse keys they do not know: only game_dir, cache_dir and data_dir are written. The cache and data
    // sit beside the install (bin\), so they move with the runner.
    const QString victoryCache = QStringLiteral("{runnerDir}/cache");
    const QList<QPair<QString, QString>> victoryEnvironment = {{QStringLiteral("VICTORY_CONFIG"), QStringLiteral("{runnerDir}/data/victory.toml")},
                                                               {QStringLiteral("VICTORY_CACHE_DIR"), victoryCache},
                                                               {QStringLiteral("VICTORY_DATA_DIR"), QStringLiteral("{runnerDir}/data")}};
    const QList<RunnerSpec::ConfigPath> victoryPaths = {{QStringLiteral("game_dir"), QStringLiteral("{gameDir}"), false},
                                                        {QStringLiteral("cache_dir"), victoryCache, true},
                                                        {QStringLiteral("data_dir"), QStringLiteral("{runnerDir}/data"), true}};
    RunnerSpec v1;
    v1.id = QStringLiteral("victory-7900xtx");
    v1.name = QStringLiteral("VIctory 7900 XTX");
    // the fork's GitHub repository and its author's account are gone (HTTP 404), and upstream VIctory
    // is under a DMCA block (HTTP 451, 2026-12-01): its home is now the copy on git.gtahub.st
    v1.forge = QStringLiteral("https://git.gtahub.st");
    v1.repo = QStringLiteral("github/avatarmanz--VIctory-7900XTX");
    v1.author = QStringLiteral("avatarmanz");
    v1.badge = QStringLiteral("AMD");
    v1.recommendFor = RunnerSpec::Vendor::Amd;
    v1.recommendWhy = QStringLiteral("VIctory 7900 XTX has code paths written for Radeon GPUs");
    v1.recommendMinRamBytes = 64ULL * 1024 * 1024 * 1024;
    v1.summary = QStringLiteral("VIctory fork with code paths for Radeon GPUs.");
    v1.licence = QStringLiteral("GPL-3.0");
    v1.note = QStringLiteral("Needs 64 GB of RAM. Its GitHub repository was deleted; XSEmu Launcher builds the audited commit from a copy of it on git.gtahub.st.");
    v1.windowsOnly = true;
    v1.install = RunnerSpec::Install::BuildFromSource;
    v1.commit = QStringLiteral("c9c932cbcc38defd8f1683d62dd298187f565031");
    v1.tree = QStringLiteral("2c208def544ad8df2b06a6da082522554b73f8cf");
    // the fork's copy first, then the copy of fxceless/victory-fork (also under the DMCA block), which
    // carries the same commit; the gtahub copy of upstream VIctory does not
    v1.remotes = {v1.cloneUrl(), QStringLiteral("https://git.gtahub.st/github/fxceless--victory-fork.git")};
    v1.toolchains = {QStringLiteral("git"), QStringLiteral("msvc"), QStringLiteral("rust")};
    v1.buildSteps = {{QStringLiteral("cargo"), QStringLiteral("build"), QStringLiteral("--locked"), QStringLiteral("--profile"), QStringLiteral("diag"),
                      QStringLiteral("-p"), QStringLiteral("victory"), QStringLiteral("--features"), QStringLiteral("diagnostics")}};
    v1.artifacts = {{QStringLiteral("diag/victory.exe"), QStringLiteral("victory.exe")}};
    v1.executable = QStringLiteral("victory.exe");
    v1.buildNote = QStringLiteral("VIctory 7900 XTX is built from source on this PC. It needs Git, Rust and the Visual Studio C++ build tools (installed if missing) and can take a while; build times have not been measured yet.");
    v1.launchArgs = {QStringLiteral("run"), QStringLiteral("{gameExe}"), QStringLiteral("--execute"), QStringLiteral("--console"), QStringLiteral("{console}")};
    // runs with VICTORY_PIPELINE_BOOK=1 write every pipeline the title creates to known-pipelines.bin, and
    // the library lists those it drew with in early-pipelines.txt; "warm --used" builds keys in both
    v1.environment = victoryEnvironment + QList<QPair<QString, QString>>{{QStringLiteral("VICTORY_PIPELINE_BOOK"), QStringLiteral("1")},
                                                                         {QStringLiteral("VICTORY_LOG"), QStringLiteral("warn")}};
    // the speed profile its author runs it with: scripts/play.ps1:15-25 sets these on every run (lines
    // 21-25 the three that -Safe leaves out, which the Safe mode switch below turns off again). Its
    // VICTORY_AMBIENT (play.ps1:19) is the light switch; VICTORY_D3D12_DRED=light is a diagnostics switch.
    for (const auto& [name, value] : QList<QPair<const char*, const char*>>{
             {"TEXTURE_NO_WAIT", "1"}, {"RELAY", "2"}, {"WIDE_BACK", "1"}, {"CARD_REHASH_RUNS", "1"}, {"JOIN_COPIES", "1"}, {"INDIRECT_WINDOW", "1"},
             {"RELAY_COPY", "1"}, {"CARD_STEPS", "2"}, {"INDIRECT_BATCH", "2"}, {"MAP_THREADS", "1"}, {"TITLE_PRIORITIES", "0"}, {"CARD_AWAKE", "1"},
             {"SHOW_AFTER", "1"}, {"THIN", "1"}, {"JOIN_PARTS", "8"}, {"UPLOAD_AHEAD", "1"}})
        v1.environment << qMakePair(QStringLiteral("VICTORY_") + QLatin1String(name), QString::fromLatin1(value));
    v1.configFile = QStringLiteral("{runnerDir}/data/victory.toml");
    v1.configPaths = victoryPaths;
    v1.precache = {{{QStringLiteral("shaders"), QStringLiteral("--jobs"), QStringLiteral("{jobs}"), QStringLiteral("{gameDir}")}, QStringLiteral("victory-shaders"), false,
                    RunnerSpec::PrecacheCancel::Kill, QStringLiteral("Translating shaders")},
                   {{QStringLiteral("warm"), QStringLiteral("--used"), QStringLiteral("--jobs"), QStringLiteral("{jobs}")}, QStringLiteral("victory-warm"), false,
                    RunnerSpec::PrecacheCancel::Kill, QStringLiteral("Building pipelines"),
                    {QStringLiteral("{cacheDir}/pipelines/known-pipelines.bin"), QStringLiteral("{cacheDir}/pipelines/early-pipelines.txt")},
                    QStringLiteral("Play once with VIctory 7900 XTX to record pipelines; the next warm-up builds them.")}};
    v1.precacheNote = QStringLiteral("Translates every shader in the game, then builds the pipelines earlier runs used. Its warm-up wants 64 GB of RAM.");
    v1.precacheMethod = QStringLiteral("Shaders + warm --used");
    v1.cacheDir = victoryCache;
    // its source reads the size the title renders at (victory-loader resolution.rs, the title's own
    // five modes), the render scale, the frame interval and the stand-in light of ambient.rs; none has
    // any interface but the environment, and no file of its own keeps them
    v1.settings = {{QStringLiteral("output"), QStringLiteral("Output size"),
                    QStringLiteral("VICTORY_OUTPUT: the size the title renders at, from its own list of display modes. Sharper and slower as it grows."),
                    {QStringLiteral("Default (the title's)"), QStringLiteral("720p"), QStringLiteral("1664x936"), QStringLiteral("1080p"), QStringLiteral("1440p"), QStringLiteral("4K")},
                    {QString(), QStringLiteral("1280x720"), QStringLiteral("1664x936"), QStringLiteral("1920x1080"), QStringLiteral("2560x1440"), QStringLiteral("3840x2160")},
                    QStringLiteral("VICTORY_OUTPUT"), {}},
                   {QStringLiteral("renderScale"), QStringLiteral("Render scale"),
                    QStringLiteral("VICTORY_RENDER_SCALE: how large the 3D scene is drawn before the title's upscaler (Series X profile). Tested at 1.0."),
                    {QStringLiteral("Default (the title's 2/3)"), QStringLiteral("0.5"), QStringLiteral("0.75"), QStringLiteral("1.0 (full)")},
                    {QString(), QStringLiteral("0.5"), QStringLiteral("0.75"), QStringLiteral("1.0")},
                    QStringLiteral("VICTORY_RENDER_SCALE"), {}},
                   {QStringLiteral("fps"), QStringLiteral("Frame rate"),
                    QStringLiteral("VICTORY_FRAME_INTERVAL_MS: lets the title run above its own 30 frames a second; the game clock stays right. Menus and videos reach 60."),
                    {QStringLiteral("Default (the title's 30)"), QStringLiteral("40"), QStringLiteral("60")},
                    {QString(), QStringLiteral("25"), QStringLiteral("16.667")},
                    QStringLiteral("VICTORY_FRAME_INTERVAL_MS"), {}},
                   {QStringLiteral("textures"), QStringLiteral("Texture loading"),
                    QStringLiteral("VICTORY_LEVELS_ON_DEMAND: detail levels fetched as they are shown, for a card short of memory. Needs tiled resources tier 2."),
                    {QStringLiteral("Default (all detail)"), QStringLiteral("On demand (less VRAM)")},
                    {QString(), QStringLiteral("1")},
                    QStringLiteral("VICTORY_LEVELS_ON_DEMAND"), {}},
                   {QStringLiteral("windowMax"), QStringLiteral("Window size limit"),
                    QStringLiteral("VICTORY_WINDOW_MAX: the largest size the game's window opens at; the picture keeps the size the title renders at."),
                    {QStringLiteral("Default (fits the screen)"), QStringLiteral("1280x720"), QStringLiteral("1920x1080"), QStringLiteral("2560x1440")},
                    {QString(), QStringLiteral("1280x720"), QStringLiteral("1920x1080"), QStringLiteral("2560x1440")},
                    QStringLiteral("VICTORY_WINDOW_MAX"), {}}};
    // play.ps1:19 sets VICTORY_AMBIENT=0.8 on every run, so the light is on unless switched off; it sets
    // no VICTORY_AMBIENT_AIR. Its -Safe (play.ps1:21-25) and -RayTracing (play.ps1:26) are switches too.
    v1.options = {{QStringLiteral("ambient"), QStringLiteral("Author's light estimate"),
                   QStringLiteral("A stand-in for the indirect light the title traces rays for (VICTORY_AMBIENT=0.8, as its play.ps1 sets on every run). "
                                  "Off, rooms with no lamp are black. Not the game's own lighting."),
                   true,
                   {{QStringLiteral("VICTORY_AMBIENT"), QStringLiteral("0.8")}}},
                  {QStringLiteral("safe"), QStringLiteral("Safe mode"),
                   QStringLiteral("Its author's first thing to try when something is wrong (play.ps1 -Safe): leaves out the newest, faster paths "
                                  "(VICTORY_UNDER_WIDE, VICTORY_LAND_ECHO, VICTORY_THIN, VICTORY_JOIN_PARTS and VICTORY_UPLOAD_AHEAD)."),
                   false,
                   {{QStringLiteral("VICTORY_UNDER_WIDE"), QStringLiteral("0")}, {QStringLiteral("VICTORY_LAND_ECHO"), QStringLiteral("0")},
                    {QStringLiteral("VICTORY_THIN"), QStringLiteral("0")}, {QStringLiteral("VICTORY_JOIN_PARTS"), QStringLiteral("1")},
                    {QStringLiteral("VICTORY_UPLOAD_AHEAD"), QStringLiteral("0")}}},
                  {QStringLiteral("rayTracing"), QStringLiteral("Ray tracing"),
                   QStringLiteral("The title's own ray-traced indirect light (VICTORY_BVH_BUILDER=1): lit interiors, about a third slower. "
                                  "The light estimate turns itself off while it runs."),
                   false,
                   {{QStringLiteral("VICTORY_BVH_BUILDER"), QStringLiteral("1")}}},
                  {QStringLiteral("panel"), QStringLiteral("Performance panel (F3)"),
                   QStringLiteral("The run's frame rate, memory and texture numbers on the picture (VICTORY_PANEL=1); F3 hides and shows it in the game."),
                   false,
                   {{QStringLiteral("VICTORY_PANEL"), QStringLiteral("1")}}}};
    v1.stop = RunnerSpec::Stop::SysCommandClose;
    v1.stopGraceMs = 5000;
    v1.embed = RunnerSpec::Embed::Docked;
    list << v1;

    RunnerSpec v2 = v1;
    v2.id = QStringLiteral("victory-dexnom");
    v2.name = QStringLiteral("VIctory (DexNom)");
    // DexNom/VIctory and upstream Marvisak/VIctory are under the DMCA block (HTTP 451, 2026-12-01): the
    // copy of the fork on git.gtahub.st is the one source left that carries 64bd58f
    v2.repo = QStringLiteral("github/DexNom--VIctory");
    v2.author = QStringLiteral("DexNom");
    v2.remotes.clear();
    v2.badge = QStringLiteral("AMD (tested on RX 7900 XTX)");
    v2.recommendWhy = QStringLiteral("VIctory (DexNom) is tested on a Radeon RX 7900 XTX");
    v2.recommendMinRamBytes = 0;
    v2.summary = QStringLiteral("VIctory fork tested on a Radeon RX 7900 XTX.");
    // its `run --console series-s` is wired through (run.rs:120-124), but its author tested Series X only and
    // its 1440p output refuses Series S (run.rs:67), so a game that uses it starts as Series X
    v2.consoleOnly = QStringLiteral("anaconda");
    v2.note = QStringLiteral("Runs as Series X only: its author tested only Series X, and its 1440p output refuses a Series S, so games that use it always start as Series X.");
    // Its own victory-play passes each choice to `victory run` as a variable (play_launcher.rs:182-282), and
    // run reads ray tracing from VICTORY_RAY_TRACING unless --rt or --no-rt is passed (main.rs:140-160,
    // config.rs:87-91), so it is off here as a variable that the game's choice can replace. Its warm-up
    // reads the same (translate.rs:313), so it translates for the mode the game runs in. victory-play
    // itself logs at warn (play_launcher.rs:215-219).
    v2.environment = victoryEnvironment + QList<QPair<QString, QString>>{{QStringLiteral("VICTORY_RAY_TRACING"), QStringLiteral("0")},
                                                                         {QStringLiteral("VICTORY_LOG"), QStringLiteral("warn")}};
    // the 7900 XTX's switches are not this fork's: 64bd58f has no VICTORY_OUTPUT and its light is
    // VICTORY_AMBIENT_FALLBACK. Its own are victory-play's flags, as the variables they become.
    v2.options = {{QStringLiteral("localGpuMemory"), QStringLiteral("GPU upload heap"),
                   QStringLiteral("The title's GPU inputs in the card's own memory where the card and driver offer it, over resizable BAR (VICTORY_LOCAL_GPU_INPUTS=1). "
                                  "Part of its author's FSR Quality profile."),
                   false,
                   {{QStringLiteral("VICTORY_LOCAL_GPU_INPUTS"), QStringLiteral("1")}}},
                  {QStringLiteral("hud"), QStringLiteral("Performance HUD"),
                   QStringLiteral("A small desktop HUD over the game's window with its frame numbers (VICTORY_DEBUG_HUD=1), on as its own victory-play starts it."),
                   true,
                   {{QStringLiteral("VICTORY_DEBUG_HUD"), QStringLiteral("1")}}}};
    v2.settings = {{QStringLiteral("rayTracing"), QStringLiteral("Ray tracing"),
                    QStringLiteral("VICTORY_RAY_TRACING: experimental. Its author's tested Radeon profile has it on, and frame times can reach seconds. Static BVH traces the prebuilt world only."),
                    {QStringLiteral("Default (off)"), QStringLiteral("On (experimental)"), QStringLiteral("Static BVH (partial)")},
                    {QString(), QStringLiteral("1"), QStringLiteral("static-bvh")},
                    QStringLiteral("VICTORY_RAY_TRACING"), {}},
                   {QStringLiteral("ambientFill"), QStringLiteral("Ambient fill"),
                    QStringLiteral("VICTORY_AMBIENT_FALLBACK: with ray tracing off, a light diffuse fill from each material's base colour keeps interiors from going black."),
                    {QStringLiteral("Default (on)"), QStringLiteral("Off")},
                    {QString(), QStringLiteral("0")},
                    QStringLiteral("VICTORY_AMBIENT_FALLBACK"), {}},
                   {QStringLiteral("output"), QStringLiteral("Output size"),
                    QStringLiteral("VICTORY_NATIVE_1440P: 2560x1440 in place of the Series X's 4K, lighter on the card. Needs the unchanged retail executable."),
                    {QStringLiteral("Default (the title's 4K)"), QStringLiteral("2560x1440")},
                    {QString(), QStringLiteral("1")},
                    QStringLiteral("VICTORY_NATIVE_1440P"), {}},
                   {QStringLiteral("scene1080"), QStringLiteral("1080p scene"),
                    QStringLiteral("VICTORY_RENDER_1080P: draws the scene at 1080p and shows it at 2560x1440, which it sets up on its own. Needs the unchanged retail executable."),
                    {QStringLiteral("Default (off)"), QStringLiteral("1080p scene, 1440p output")},
                    {QString(), QStringLiteral("1")},
                    QStringLiteral("VICTORY_RENDER_1080P"), {}},
                   {QStringLiteral("textures"), QStringLiteral("Texture loading"),
                    QStringLiteral("VICTORY_LEVELS_ON_DEMAND: detail levels fetched as they are shown, as its author's FSR Quality profile does. Needs tiled resources tier 2."),
                    {QStringLiteral("Default (all detail)"), QStringLiteral("On demand (less VRAM)")},
                    {QString(), QStringLiteral("1")},
                    QStringLiteral("VICTORY_LEVELS_ON_DEMAND"), {}}};
    v2.commit = QStringLiteral("64bd58f5fb794216894bc0e33e03a3a64d19c347");
    v2.tree = QStringLiteral("34844940e7b4325f8c7cc5a202b29460d29cfa74");
    // the BCPack format tables the build embeds, from the commit of upstream VIctory its own setup script
    // fetches them from, now out of the git.gtahub.st copy of that repository
    v2.fetches = {{QStringLiteral("https://git.gtahub.st/github/Marvisak--VIctory/raw/commit/2849477415a46f5a079c85cf3e64a3dff32f713c/crates/victory-formats/src/bcpack-tables.bin"),
                   QStringLiteral("1f1d4760419202bb5672f0c428ce51e456b5d08fbaec8f371d043fd94e01c36b"),
                   QStringLiteral("crates/victory-formats/src/bcpack-tables.bin")}};
    v2.buildSteps = {{QStringLiteral("cargo"), QStringLiteral("build"), QStringLiteral("--locked"), QStringLiteral("--release"), QStringLiteral("-p"), QStringLiteral("victory"),
                      QStringLiteral("--features"), QStringLiteral("diagnostics"), QStringLiteral("--bins"), QStringLiteral("--target"), QStringLiteral("x86_64-pc-windows-msvc")}};
    v2.artifacts = {{QStringLiteral("x86_64-pc-windows-msvc/release/victory.exe"), QStringLiteral("victory.exe")}};
    v2.buildNote = QStringLiteral("VIctory (DexNom) is built from source on this PC. It needs Git, Rust and the Visual Studio C++ build tools (installed if missing) and can take a while; build times have not been measured yet.");
    v2.launchArgs = {QStringLiteral("run"), QStringLiteral("{gameExe}"), QStringLiteral("--execute"), QStringLiteral("--console"), QStringLiteral("{console}")};
    v2.precache = {{{QStringLiteral("warm"), QStringLiteral("--jobs"), QStringLiteral("{jobs}"), QStringLiteral("{gameDir}")}, QStringLiteral("victory-dexnom"), false,
                    RunnerSpec::PrecacheCancel::Kill, QStringLiteral("Translating shaders")}};
    v2.precacheNote = QStringLiteral("Translates the game's shaders and builds its compute pipelines.");
    v2.precacheMethod = QStringLiteral("victory.exe warm");
    list << v2;

    // stellarr-studio/kelvaroq v0.2.0 (0a3c30d): vendor-neutral and capability-probed, measured on an
    // RTX 5080. Its keyboard input needs its own top-level window in the foreground and its swap chain
    // binds to the first visible top-level window, so it is never reparented: it keeps its own window.
    RunnerSpec k;
    k.id = QStringLiteral("kelvaroq");
    k.name = QStringLiteral("Kelvaroq");
    k.repo = QStringLiteral("stellarr-studio/kelvaroq");
    k.badge = QStringLiteral("Vendor-neutral \u00B7 tuned on RTX 5080");
    k.recommendFor = RunnerSpec::Vendor::Nvidia;
    k.recommendWhy = QStringLiteral("Kelvaroq is vendor-neutral and was tuned on an RTX 5080");
    k.summary = QStringLiteral("Vendor-neutral; its authors measured it on a GeForce RTX 5080.");
    k.licence = QStringLiteral("GPL-3.0");
    k.note = QStringLiteral("Kelvaroq reports the game's licence as active and always runs offline.");
    k.windowsOnly = true;
    k.install = RunnerSpec::Install::ReleaseAsset;
    k.releaseTag = QStringLiteral("v0.2.0");
    k.assetName = QStringLiteral("Kelvaroq-0.2.0-windows-x64.zip");
    k.assetSha256 = QStringLiteral("c2f99a3cdaab06bcf025d0f5a1b0c25143dd8ce7edfd4362edbfd84f9d1d5885");
    k.executable = QStringLiteral("native/kelvaroq-engine.exe");
    k.fileSha256 = {{QStringLiteral("native/kelvaroq-engine.exe"), QStringLiteral("1b3efe68185bd2dc8c7bf36fa8c087c6459dacb09dc61db4881970c9c84d6eae")}};
    k.copyFiles = {{QStringLiteral("vcruntime140.dll"), QStringLiteral("native/vcruntime140.dll")}};
    k.launchArgs = {QStringLiteral("run"), QStringLiteral("{gameExe}"), QStringLiteral("--console"), QStringLiteral("{console}"), QStringLiteral("--execute")};
    k.environment = {{QStringLiteral("VICTORY_GAME_DIR"), QStringLiteral("{gameExeDir}")},
                     {QStringLiteral("VICTORY_CACHE_DIR"), QStringLiteral("{runnerDir}/cache")},
                     {QStringLiteral("VICTORY_DATA_DIR"), QStringLiteral("{runnerDir}/data")},
                     {QStringLiteral("VICTORY_LOG"), QStringLiteral("info")}};
    // the engine runs on its own limits: Kelvaroq.exe's Automatic profile (src/launcher/Hardware.cs) and
    // its --experimental-render (src/native.rs) only set variables before starting it, so both are here
    k.options = {{QStringLiteral("smallPc"), QStringLiteral("Smaller-PC memory limits"),
                  QStringLiteral("Kelvaroq's own limits for a card under 10 GB or a PC under 16 GB of RAM (VICTORY_TEXTURE_STAGE_MB, VICTORY_CARD_BUFFERS_MB, "
                                 "VICTORY_QUEUE2_LANDING_MB): smaller texture uploads and GPU buffers per frame. Off keeps the engine's own limits."),
                  false,
                  {{QStringLiteral("VICTORY_TEXTURE_STAGE_MB"), QStringLiteral("64")},
                   {QStringLiteral("VICTORY_CARD_BUFFERS_MB"), QStringLiteral("256")},
                   {QStringLiteral("VICTORY_QUEUE2_LANDING_MB"), QStringLiteral("32")}}},
                 {QStringLiteral("experimentalRender"), QStringLiteral("Experimental memory profile"),
                  QStringLiteral("Kelvaroq's older test profile (--experimental-render): larger windows for VRAM transfers and small read-only resources. "
                                 "Its authors found it no faster on an RTX 5080."),
                  false,
                  {{QStringLiteral("VICTORY_GPU_UPLOAD_READONLY_MB"), QStringLiteral("256")},
                   {QStringLiteral("VICTORY_CARD_READONLY_MB"), QStringLiteral("128")},
                   {QStringLiteral("VICTORY_RECYCLE_COMPARE_SLOTS"), QStringLiteral("1")},
                   {QStringLiteral("VICTORY_GPU_CONSTANT_FILLS"), QStringLiteral("1")},
                   {QStringLiteral("VICTORY_TEXTURE_NO_WAIT"), QStringLiteral("1")},
                   {QStringLiteral("VICTORY_TEXTURE_SCOPED_REMAP"), QStringLiteral("1")},
                   {QStringLiteral("VICTORY_DESCRIPTOR_SYNC_BATCH"), QStringLiteral("1")},
                   {QStringLiteral("VICTORY_ROOT_BIND_CACHE"), QStringLiteral("1")},
                   {QStringLiteral("VICTORY_RELAY_COPY_RUNS"), QStringLiteral("1")},
                   {QStringLiteral("VICTORY_PIPELINE_EARLY_WITHOUT_LIBRARY"), QStringLiteral("1")},
                   {QStringLiteral("VICTORY_SCOPED_CARD_BARRIERS"), QStringLiteral("1")}}}};
    k.precache = {{{QStringLiteral("precompile"), QStringLiteral("--check")}, QStringLiteral("kelvaroq"), true, RunnerSpec::PrecacheCancel::Kill, QStringLiteral("Checking what to build"),
                   {}, QStringLiteral("Play once with Kelvaroq, then warm up.")},
                  {{QStringLiteral("precompile")}, QStringLiteral("kelvaroq"), false, RunnerSpec::PrecacheCancel::CloseStdin, QStringLiteral("Building pipelines")}};
    k.precacheNote = QStringLiteral("Kelvaroq learns which pipelines a game needs while it plays, so its pre-cache has work only after the game ran once with it.");
    k.precacheMethod = QStringLiteral("Shader preload");
    k.cacheDir = QStringLiteral("{runnerDir}/cache");
    k.windowReadyLine = QStringLiteral("presenting to a window");
    k.stop = RunnerSpec::Stop::SysCommandClose;
    k.stopGraceMs = 10000;
    k.embed = RunnerSpec::Embed::Docked;

    // rpatty-dev/PercyScarlett v1.0.0: a VIctory-lineage runtime (credits fxceless's victory-fork,
    // ScarlettPort and XCL) for an 8 GB NVIDIA card, measured on an RTX 2060 SUPER. The release is a zip
    // with one top-level folder and Windows-style separators; its play.bat is the documented entry and
    // the command line below is that bat's, verbatim. It declares no pre-cache: its first visit to a
    // scene compiles that scene's pipelines, and the cache is reused after that (its `victory.exe warm`
    // needs a hash list from a prior run, so wiring it needs a run first).
    RunnerSpec pc;
    pc.id = QStringLiteral("percyscarlett");
    pc.name = QStringLiteral("PercyScarlett");
    pc.repo = QStringLiteral("rpatty-dev/PercyScarlett");
    pc.badge = QStringLiteral("NVIDIA \u00B7 8 GB card");
    pc.recommendFor = RunnerSpec::Vendor::Nvidia;
    pc.recommendWhy = QStringLiteral("PercyScarlett was tuned on an 8 GB RTX 2060 SUPER");
    pc.recommendMinRamBytes = 16ull * 1024 * 1024 * 1024;
    pc.summary = QStringLiteral("VIctory lineage for 8 GB NVIDIA cards: reaches the opening prison scene, a few frames a second.");
    pc.licence = QStringLiteral("GPL-3.0");
    pc.note = QStringLiteral("PercyScarlett always runs the game as a Series S, whatever the game's console setting (its play.bat passes --console series-s). "
                             "Its first visit to a scene compiles that scene's pipelines, so the picture can be dark or incomplete for the first minutes; the cache is kept for later runs. "
                             "It reports the game's licence as active.");
    pc.windowsOnly = true;
    pc.install = RunnerSpec::Install::ReleaseAsset;
    pc.releaseTag = QStringLiteral("v1.0.0");
    pc.assetName = QStringLiteral("PercyScarlett_v1.0.0_runtime_Win64.zip");
    pc.assetSha256 = QStringLiteral("776770c03bed58b58141b59f97dc6062b6e252804eca91454871996a97531fad");
    pc.executable = QStringLiteral("victory.exe");
    pc.fileSha256 = {{QStringLiteral("victory.exe"), QStringLiteral("45a8140d3bde7ce45c436d300406b1b8b4ea54f28ed115f340e007eea8702531")}};
    pc.launchArgs = {QStringLiteral("run"), QStringLiteral("{gameExe}"), QStringLiteral("--execute"), QStringLiteral("--console"), QStringLiteral("series-s")};
    // its runtime defaults its cache and its persistent title storage to %LOCALAPPDATA%\victory, which
    // would leave them behind when the runner is moved: these two put them in the runner's own folder,
    // the way every other runner here does, and its own build errors out asking for them by name if it
    // cannot find a user directory
    pc.environment = {{QStringLiteral("VICTORY_GAME_DIR"), QStringLiteral("{gameExeDir}")},
                      {QStringLiteral("VICTORY_CACHE_DIR"), QStringLiteral("{runnerDir}/cache")},
                      {QStringLiteral("VICTORY_DATA_DIR"), QStringLiteral("{runnerDir}/data")}};
    // two of the switches its guide lists (docs/PROLOGUE.md, "Useful switches"); play.bat sets the first
    pc.options = {{QStringLiteral("levelsOnDemand"), QStringLiteral("Load texture detail on demand"),
                   QStringLiteral("Loads texture levels as the game needs them (VICTORY_LEVELS_ON_DEMAND): about 3 GB less VRAM, which an 8 GB card needs. "
                                  "Turn it off only on a card with more memory."),
                   true,
                   {{QStringLiteral("VICTORY_LEVELS_ON_DEMAND"), QStringLiteral("1")}}}};
    pc.settings = {{QStringLiteral("textureBudget"), QStringLiteral("Texture memory cap"),
                    QStringLiteral("VICTORY_TEXTURE_BUDGET_MB: a fixed cap on texture memory instead of following the card's budget. "
                                   "More shows more texture detail, but is slower once the card runs out and spills into the PC's memory."),
                    {QStringLiteral("Default (follows the card)"), QStringLiteral("6 GB"), QStringLiteral("8 GB")},
                    {QString(), QStringLiteral("6144"), QStringLiteral("8192")},
                    QStringLiteral("VICTORY_TEXTURE_BUDGET_MB"), {}}};
    pc.clearEnvironment = {QStringLiteral("VICTORY_LEVELS_ON_DEMAND"), QStringLiteral("VICTORY_TEXTURE_BUDGET_MB")};
    pc.cacheDir = QStringLiteral("{runnerDir}/cache");
    pc.stop = RunnerSpec::Stop::CloseWindow;
    pc.stopGraceMs = 10000;
    pc.embed = RunnerSpec::Embed::Docked;

    // SandBar-developer/VIctory-SandBar (GPL-3.0-or-later; not a GitHub fork, but it carries VIctory-NVIDIA's
    // history up to 2026-11-29 and foxhound's work under it): VIctory-NVIDIA's `victory play`, F1 menu
    // and switches, plus a memory model that places the title's memory in the card's own memory over
    // resizable BAR. Each release is a zip with victory.exe at its root and a .sha256 beside it; the pin
    // below is that file's SHA-256, which is also GitHub's digest of the asset. Asset names carry the
    // version and the commit (VIctory-SandBar-<version>-<commit>.zip), which pin_runners.py and
    // RunnerUpdate follow. Like VIctory-NVIDIA, `play` clears every VICTORY_* it was started with but
    // its paths (play.rs, KEPT), and what its F1 menu saved in victory-settings.txt wins over its own
    // flags, so every choice here is a `--set`, which wins over both (play.rs, settings()).
    const auto victorySet = [](const QString& name, const QString& value) { return QStringList{QStringLiteral("--set"), name + QLatin1Char('=') + value}; };
    RunnerSpec sb;
    sb.id = QStringLiteral("sandbar");
    sb.name = QStringLiteral("VIctory-SandBar");
    sb.repo = QStringLiteral("SandBar-developer/VIctory-SandBar");
    sb.badge = QStringLiteral("NVIDIA RTX \u00B7 resizable BAR");
    sb.recommendFor = RunnerSpec::Vendor::Nvidia;
    // its README asks for 32 GB of RAM and an RTX card (mesh shaders and shader model 6.6); a 32 GB
    // PC reports a little under 32 GiB, so the bar is 30 GiB, as Foxhound's is
    sb.recommendMinRamBytes = 30ULL * 1024 * 1024 * 1024;
    sb.recommendNeedsMeshShaders = true;
    sb.recommendNeedsGpuUploadHeaps = true;
    // its README's requirement, as its author words it, tidied for the card
    sb.disclaimer = QStringLiteral("VIctory-SandBar's memory model puts the title's memory in the card's own memory through resizable BAR (ReBar), using Direct3D 12 GPU upload heaps. "
                                   "Microsoft's runtime offers them only on Windows 11 24H2 (build 26100) or newer, and only when all of the card's memory is visible through ReBar. "
                                   "Windows 10 and Windows 11 23H2 or older never offer them, even with ReBar on. "
                                   "NVIDIA gives GeForce RTX 20 and GTX 16 cards no ReBar support, so they cannot use it at all.");
    sb.recommendWhy = QStringLiteral("VIctory-SandBar continues VIctory-NVIDIA with a memory model for GeForce RTX cards with resizable BAR");
    sb.summary = QStringLiteral("VIctory-NVIDIA continued, with DLSS, frame generation and the title's memory placed in the card's memory over resizable BAR.");
    sb.licence = QStringLiteral("GPL-3.0-or-later");
    sb.note = QStringLiteral("Without GPU upload heaps it still runs, a little slower, and says so in a message box at the start. RTX 20 runs it without the memory model; "
                             "GTX cards do not run it. Needs 32 GB of RAM. "
                             "Its first start asks whether to fetch NVIDIA's DLSS files from NVIDIA's GitHub (and on Windows 10 Microsoft's Direct3D 12 runtime); "
                             "the runner does that itself, this launcher never does. MFG Unlocker, a third-party mod it can load, stays off. "
                             "It reports the game's licence as active. victory.exe is unsigned, so Windows and some antivirus programs warn about it.");
    sb.windowsOnly = true;
    sb.install = RunnerSpec::Install::ReleaseAsset;
    sb.releaseTag = QStringLiteral("v0.3.1");
    sb.assetName = QStringLiteral("VIctory-SandBar-0.3.1-d16230da.zip");
    sb.assetSha256 = QStringLiteral("6b1806b97a2add033956f7943fc260f04930e66b3672101d52a117ef0c3e388e");
    sb.executable = QStringLiteral("victory.exe");
    // the game's console reaches --series-s until its F1 menu saves one; MFG Unlocker (someone else's
    // DLL, which it would download and load into the game) and the switch that forces it on RTX 40 stay off
    sb.launchArgs = QStringList{QStringLiteral("play"), QStringLiteral("{gameExe}"), QStringLiteral("{seriesS}")}
                    + victorySet(QStringLiteral("VICTORY_MFG_UNLOCKER"), QStringLiteral("0")) + victorySet(QStringLiteral("VICTORY_FORCE_MFG_RTX40"), QStringLiteral("0"));
    // VICTORY_HOME keeps its F1 settings, logs, saves, caches and the NVIDIA and AMD files it fetches in its own
    // runner folder, not in %LOCALAPPDATA%\victory, which other VIctory builds share. Its cache is left to
    // VICTORY_HOME (cache\): with VICTORY_CACHE_DIR named it keeps the shaders of an older build after an update.
    sb.environment = {{QStringLiteral("VICTORY_HOME"), QStringLiteral("{runnerDir}")},
                      {QStringLiteral("VICTORY_GAME_DIR"), QStringLiteral("{gameExeDir}")},
                      {QStringLiteral("VICTORY_DATA_DIR"), QStringLiteral("{runnerDir}/data")}};
    // kept by `play` from its surroundings, so a launcher-wide one would point it elsewhere
    sb.clearEnvironment = {QStringLiteral("VICTORY_CONFIG"), QStringLiteral("VICTORY_CACHE_DIR"), QStringLiteral("VICTORY_KEYS"), QStringLiteral("VICTORY_MENU_FILE"),
                           QStringLiteral("VICTORY_MFG_UNLOCKER_DLL"), QStringLiteral("VICTORY_ALLOW_MODDED")};
    // A switch's runner-default side passes nothing, so its F1 menu's own choice rules until the switch is
    // turned to the other side: the menu saves only rows changed in a run, and a \`--set\` passed at every
    // start would undo such a change at the next one.
    const auto menuSwitch = [&victorySet](const char* key, const char* label, const char* description, bool on, const char* name, const char* other) {
        const QStringList set = victorySet(QLatin1String(name), QLatin1String(other));
        return RunnerSpec::Option{QLatin1String(key), QLatin1String(label), QLatin1String(description), on, {}, on ? QStringList{} : set, on ? set : QStringList{}};
    };
    // its F1 menu's Display, Lighting and Controls rows (crates/victory-gpu/src/host/menu.rs, ITEMS), with its defaults
    sb.options = {menuSwitch("fullscreen", "Borderless fullscreen", "A borderless window that covers the screen (VICTORY_FULLSCREEN). Off: what its F1 menu chose. Alt+Enter switches it in the game.",
                           false, "VICTORY_FULLSCREEN", "1"),
                  menuSwitch("fpsLine", "FPS at the top", "The frame rate and frame time line at the top of the picture (VICTORY_FPS_LINE). On: what its F1 menu chose.", true,
                           "VICTORY_FPS_LINE", "0"),
                  menuSwitch("reflections", "Reflection estimate", "A stand-in for what reflections would show, instead of only the sky (VICTORY_AMBIENT_SPECULAR). It can take odd colours. Off: what its F1 menu chose.",
                           false, "VICTORY_AMBIENT_SPECULAR", "1"),
                  menuSwitch("mouseKeyboard", "Mouse and keyboard", "Plays with the mouse and keyboard in place of a pad (VICTORY_MNK); keys are in bindings.ini in the runner's folder. Off: what its F1 menu chose.",
                           false, "VICTORY_MNK", "1"),
                  menuSwitch("mouseCapture", "Lock cursor to window", "Keeps the mouse cursor inside the game window (VICTORY_MOUSE_CAPTURE); F9 switches it in the game. Off: what its F1 menu chose.", false,
                           "VICTORY_MOUSE_CAPTURE", "1"),
                  menuSwitch("englishKeys", "Force English keyboard layout", "Types with the English layout whatever the Windows input language is (VICTORY_IME_ENGLISH). Off: what its F1 menu chose.", false,
                           "VICTORY_IME_ENGLISH", "1")};
    const QStringList menuSetValue = {QStringLiteral("--set"), QStringLiteral("%1={value}")};
    const auto menuSetting = [&menuSetValue](const char* key, const char* label, const char* description, QStringList labels, QStringList values, const char* name) {
        return RunnerSpec::Setting{QLatin1String(key), QLatin1String(label), QLatin1String(description), std::move(labels), std::move(values), {},
                                   {menuSetValue[0], menuSetValue[1].arg(QLatin1String(name))}};
    };
    sb.settings = {
        menuSetting("fps", "Frame rate cap", "VICTORY_FRAME_INTERVAL_US: the most frames a second, over the F1 menu's FRAME RATE CAP. 30 is the console's own rate.",
                  {QStringLiteral("Default (the F1 menu's)"), QStringLiteral("30"), QStringLiteral("60"), QStringLiteral("120")},
                  {QString(), QStringLiteral("33333"), QStringLiteral("16667"), QStringLiteral("8333")}, "VICTORY_FRAME_INTERVAL_US"),
        menuSetting("vram", "Video memory limit", "VICTORY_VRAM_BUDGET_MB: the most video memory the game aims to use. Auto is what Windows says the card can give; set it below the card's size if other programs need room.",
                  {QStringLiteral("Default (Auto)"), QStringLiteral("4 GB"), QStringLiteral("6 GB"), QStringLiteral("8 GB"), QStringLiteral("10 GB"), QStringLiteral("12 GB")},
                  {QString(), QStringLiteral("4096"), QStringLiteral("6144"), QStringLiteral("8192"), QStringLiteral("10240"), QStringLiteral("12288")}, "VICTORY_VRAM_BUDGET_MB"),
        menuSetting("dlssPreset", "DLSS model", "VICTORY_DLSS_PRESET: which DLSS model upscales while DLSS is on in the F1 menu. Default is the one the game ships with; Auto picks NVIDIA's choice for the mode.",
                  {QStringLiteral("Default (the game's)"), QStringLiteral("Auto (by mode)"), QStringLiteral("K"), QStringLiteral("J"), QStringLiteral("M"), QStringLiteral("L")},
                  {QString(), QStringLiteral("auto"), QStringLiteral("k"), QStringLiteral("j"), QStringLiteral("m"), QStringLiteral("l")}, "VICTORY_DLSS_PRESET"),
        menuSetting("ambient", "Light estimate", "VICTORY_AMBIENT: light for places the game lights with ray tracing, made without it. Higher is brighter indoors and in shade; off leaves them much darker.",
                  {QStringLiteral("Default (0.8)"), QStringLiteral("1"), QStringLiteral("0.5"), QStringLiteral("Off")},
                  {QString(), QStringLiteral("1"), QStringLiteral("0.5"), QStringLiteral("0")}, "VICTORY_AMBIENT"),
        menuSetting("fog", "Fog cap", "VICTORY_AMBIENT_AIR: how bright fog and haze may get with the light estimate. None leaves fog as the game makes it.",
                  {QStringLiteral("Default (1)"), QStringLiteral("1.5"), QStringLiteral("2"), QStringLiteral("None")},
                  {QString(), QStringLiteral("1.5"), QStringLiteral("2"), QStringLiteral("0")}, "VICTORY_AMBIENT_AIR"),
        menuSetting("shadowLift", "Gray shadow lift", "VICTORY_SHADOW_LIFT: brightens the darkest pixels before the HUD is drawn, for scenes that look too dark on your screen.",
                  {QStringLiteral("Default (off)"), QStringLiteral("20%"), QStringLiteral("50%"), QStringLiteral("100%")},
                  {QString(), QStringLiteral("0.06"), QStringLiteral("0.15"), QStringLiteral("0.3")}, "VICTORY_SHADOW_LIFT"),
        menuSetting("leaveOut", "Decal defrag and heat haze", "VICTORY_LEAVE_OUT: two passes of the game it can skip. Leave the heat haze out if characters smear with DLSS or frame generation.",
                  {QStringLiteral("Default (run both)"), QStringLiteral("Heat haze left out"), QStringLiteral("Both left out")},
                  {QString(), QStringLiteral("731a39171b568298"), QStringLiteral("02384a60fda6f2d0,731a39171b568298")}, "VICTORY_LEAVE_OUT"),
        menuSetting("controls", "Controls", "VICTORY_CONTROLS: Auto mixes pad and keyboard; Keyboard emulates a pad with keys; Gamepad reads Xbox pads (Sony pads without one); DualSense reads a DualSense directly.",
                  {QStringLiteral("Default (Auto)"), QStringLiteral("Keyboard"), QStringLiteral("Gamepad"), QStringLiteral("DualSense")},
                  {QString(), QStringLiteral("keyboard"), QStringLiteral("gamepad"), QStringLiteral("dualsense")}, "VICTORY_CONTROLS")};
    sb.cacheDir = QStringLiteral("{runnerDir}/cache");
    // `victory preload` prints what Darner's does (the same translate.rs and warm.rs lines)
    sb.precache = {{{QStringLiteral("preload")}, QStringLiteral("darner-preload"), false, RunnerSpec::PrecacheCancel::Kill, {}, {}, {}}};
    sb.precacheNote = QStringLiteral("Translates every shader of the game, then builds the pipelines earlier runs recorded. A first preload takes a long time; stopped, the next one goes on from there.");
    sb.precacheMethod = QStringLiteral("victory.exe preload");
    sb.stop = RunnerSpec::Stop::CloseWindow;
    sb.stopGraceMs = 10000;
    sb.embed = RunnerSpec::Embed::Docked;

    // Darner: VIctory-NVIDIA under its new name, from the same author, on Codeberg since the GitHub
    // repository went under a DMCA block (HTTP 451, 2026-12-01). The same program renamed: darner.exe,
    // DARNER_* switches (VICTORY_* ones still read), its home in DARNER_HOME. With no `repo` nothing
    // asks a forge for a newer release and the daily pin job leaves it alone: a release is vetted, then
    // pinned here by hand.
    RunnerSpec dn;
    dn.id = QStringLiteral("darner");
    dn.name = QStringLiteral("Darner");
    // Codeberg's TrustNo1-Coder/Darner is gone (HTTP 404) and the CodeFloe home its last release names
    // shows no repository: the copy on git.gtahub.st, where the VIctory forks' copies are too, carries
    // the same releases, darner.exe of the pin included (same SHA-256). With a repository the update
    // check offers a newer release from it, marked Unverified (Gitea publishes no digest, and these
    // releases carry no checksum file), and pin_runners.py names it but leaves the pin to a person.
    dn.forge = QStringLiteral("https://git.gtahub.st");
    dn.repo = QStringLiteral("github/codeberg.org--TrustNo1-Coder--Darner");
    dn.author = QStringLiteral("TrustNo1-Coder");
    dn.badge = QStringLiteral("NVIDIA RTX");
    dn.recommendFor = RunnerSpec::Vendor::Nvidia;
    dn.recommendWhy = QStringLiteral("Darner (formerly VIctory-NVIDIA) is tuned for NVIDIA RTX GPUs");
    dn.summary = QStringLiteral("VIctory-NVIDIA under its new name, for NVIDIA RTX, with DLSS and optional frame generation.");
    dn.licence = QStringLiteral("GPL-3.0");
    dn.note = QStringLiteral("Starts in Series S mode. DLSS needs NVIDIA's files, which this release does not include. "
                             "The runner can fetch optional graphics components itself, including the Direct3D 12 runtime on Windows 10. "
                             "MFG Unlocker, a third-party mod it can load, stays off. Its first start reads the F1 settings VIctory-NVIDIA saved.");
    dn.windowsOnly = true;
    dn.install = RunnerSpec::Install::ReleaseAsset;
    dn.releaseTag = QStringLiteral("v2026.12.01.02");
    dn.assetName = QStringLiteral("darner.exe");
    dn.assetSha256 = QStringLiteral("58f8193edfbf0b34f1bf1fd49dcced1666bba9c7446907de11cfe4311b703c29");
    dn.executable = dn.assetName;
    // `--set` wins over what its F1 menu saved: MFG Unlocker (someone else's DLL, which it would
    // download and load into the game) stays off, and so does the switch that forces it on RTX 40
    dn.launchArgs = {QStringLiteral("play"), QStringLiteral("{gameExe}"), QStringLiteral("--series-s"),
                     QStringLiteral("--set"), QStringLiteral("DARNER_MFG_UNLOCKER=0"),
                     QStringLiteral("--set"), QStringLiteral("DARNER_FORCE_MFG_RTX40=0")};
    // DARNER_HOME keeps everything it writes in its own runner folder. Without it, its first start
    // moves %LOCALAPPDATA%\victory (where other VIctory builds keep their files) to %LOCALAPPDATA%\darner.
    dn.environment = {{QStringLiteral("DARNER_HOME"), QStringLiteral("{runnerDir}")},
                      {QStringLiteral("DARNER_GAME_DIR"), QStringLiteral("{gameExeDir}")},
                      {QStringLiteral("DARNER_CACHE_DIR"), QStringLiteral("{runnerDir}/cache")},
                      {QStringLiteral("DARNER_DATA_DIR"), QStringLiteral("{runnerDir}/data")},
                      {QStringLiteral("DARNER_PIPELINE_BOOK"), QStringLiteral("1")},
                      {QStringLiteral("DARNER_HOST_WAVE"), QStringLiteral("32")}};
    // it reads a VICTORY_X it was started with as DARNER_X, so the old names are kept out too
    dn.clearEnvironment = {QStringLiteral("DARNER_CONFIG"), QStringLiteral("DARNER_KEYS"), QStringLiteral("DARNER_MFG_UNLOCKER_DLL"),
                           QStringLiteral("VICTORY_HOME"), QStringLiteral("VICTORY_CONFIG"), QStringLiteral("VICTORY_KEYS"),
                           QStringLiteral("VICTORY_MFG_UNLOCKER"), QStringLiteral("VICTORY_MFG_UNLOCKER_DLL"), QStringLiteral("VICTORY_FORCE_MFG_RTX40")};
    // its F1 menu's Display, Lighting and Controls rows (crates/darner-gpu/src/host/menu.rs, ITEMS), with
    // its defaults; at a switch's default nothing is passed, so what the F1 menu saved applies
    dn.options = {menuSwitch("fullscreen", "Borderless fullscreen", "A borderless window that covers the screen (DARNER_FULLSCREEN). Off: what its F1 menu chose. Alt+Enter switches it in the game.",
                             false, "DARNER_FULLSCREEN", "1"),
                  menuSwitch("fpsLine", "FPS at the top", "The frame rate and frame time line at the top of the picture (DARNER_FPS_LINE). On: what its F1 menu chose.", true,
                             "DARNER_FPS_LINE", "0"),
                  menuSwitch("reflections", "Reflection estimate", "A stand-in for what reflections would show, instead of only the sky (DARNER_AMBIENT_SPECULAR). It can take odd colours. Off: what its F1 menu chose.",
                             false, "DARNER_AMBIENT_SPECULAR", "1"),
                  menuSwitch("mouseKeyboard", "Mouse and keyboard", "Plays with the mouse and keyboard in place of a pad (DARNER_MNK); keys are in bindings.ini in the runner's folder. Off: what its F1 menu chose.",
                             false, "DARNER_MNK", "1"),
                  menuSwitch("mouseCapture", "Lock cursor to window", "Keeps the mouse cursor inside the game window (DARNER_MOUSE_CAPTURE). Off: what its F1 menu chose.", false,
                             "DARNER_MOUSE_CAPTURE", "1"),
                  menuSwitch("englishKeys", "Force English keyboard layout", "Types with the English layout whatever the Windows input language is (DARNER_IME_ENGLISH). Off: what its F1 menu chose.", false,
                             "DARNER_IME_ENGLISH", "1"),
                  menuSwitch("vehicleCenter", "Vehicle camera auto-centre", "Turns the camera back behind a vehicle after mouse look (DARNER_VEHICLE_AUTO_CENTER). Off: what its F1 menu chose.", false,
                             "DARNER_VEHICLE_AUTO_CENTER", "1")};
    dn.settings = {
        menuSetting("fps", "Frame rate cap", "DARNER_FRAME_INTERVAL_US: the rate frames begin at, over whatever the F1 menu saved. 30 is the title's own rate.",
                    {QStringLiteral("Default (the F1 menu's)"), QStringLiteral("30"), QStringLiteral("60"), QStringLiteral("120")},
                    {QString(), QStringLiteral("33333"), QStringLiteral("16667"), QStringLiteral("8333")}, "DARNER_FRAME_INTERVAL_US"),
        menuSetting("textureQuality", "Texture quality", "DARNER_TEXTURE_QUALITY: smaller copies of large textures to save video memory, blurrier up close.",
                    {QStringLiteral("Default (full)"), QStringLiteral("High"), QStringLiteral("Medium"), QStringLiteral("Half"), QStringLiteral("Low")},
                    {QString(), QStringLiteral("high"), QStringLiteral("medium"), QStringLiteral("half"), QStringLiteral("low")}, "DARNER_TEXTURE_QUALITY"),
        menuSetting("vram", "Video memory limit", "DARNER_VRAM_BUDGET_MB: the most video memory the game aims to use. Auto is what Windows says the card can give; set it below the card's size if other programs need room.",
                    {QStringLiteral("Default (Auto)"), QStringLiteral("4 GB"), QStringLiteral("6 GB"), QStringLiteral("8 GB"), QStringLiteral("10 GB"), QStringLiteral("12 GB")},
                    {QString(), QStringLiteral("4096"), QStringLiteral("6144"), QStringLiteral("8192"), QStringLiteral("10240"), QStringLiteral("12288")}, "DARNER_VRAM_BUDGET_MB"),
        menuSetting("dlssPreset", "DLSS model", "DARNER_DLSS_PRESET: which DLSS model upscales while DLSS is on in the F1 menu. Default is the one the game ships with; Auto picks NVIDIA's choice for the mode.",
                    {QStringLiteral("Default (the game's)"), QStringLiteral("Auto (by mode)"), QStringLiteral("K"), QStringLiteral("J"), QStringLiteral("M"), QStringLiteral("L")},
                    {QString(), QStringLiteral("auto"), QStringLiteral("k"), QStringLiteral("j"), QStringLiteral("m"), QStringLiteral("l")}, "DARNER_DLSS_PRESET"),
        menuSetting("sharpen", "Sharpening (NIS)", "DARNER_SHARPEN: NVIDIA image sharpening after DLSS. It does nothing while DLSS is off.",
                    {QStringLiteral("Default (off)"), QStringLiteral("0.2"), QStringLiteral("0.35"), QStringLiteral("0.5"), QStringLiteral("0.7"), QStringLiteral("1")},
                    {QString(), QStringLiteral("0.2"), QStringLiteral("0.35"), QStringLiteral("0.5"), QStringLiteral("0.7"), QStringLiteral("1")}, "DARNER_SHARPEN"),
        menuSetting("ambient", "Light estimate", "DARNER_AMBIENT: light for places the game lights with ray tracing, made without it. Higher is brighter indoors and in shade; off leaves them much darker.",
                    {QStringLiteral("Default (0.8)"), QStringLiteral("1"), QStringLiteral("0.5"), QStringLiteral("Off")},
                    {QString(), QStringLiteral("1"), QStringLiteral("0.5"), QStringLiteral("0")}, "DARNER_AMBIENT"),
        menuSetting("fog", "Fog cap", "DARNER_AMBIENT_AIR: how bright fog and haze may get with the light estimate. None leaves fog as the game makes it.",
                    {QStringLiteral("Default (1)"), QStringLiteral("1.5"), QStringLiteral("2"), QStringLiteral("None")},
                    {QString(), QStringLiteral("1.5"), QStringLiteral("2"), QStringLiteral("0")}, "DARNER_AMBIENT_AIR"),
        menuSetting("shadowLift", "Gray shadow lift", "DARNER_SHADOW_LIFT: brightens the darkest pixels before the HUD is drawn, for scenes that look too dark on your screen.",
                    {QStringLiteral("Default (off)"), QStringLiteral("20%"), QStringLiteral("50%"), QStringLiteral("100%")},
                    {QString(), QStringLiteral("0.06"), QStringLiteral("0.15"), QStringLiteral("0.3")}, "DARNER_SHADOW_LIFT"),
        menuSetting("controls", "Controls", "DARNER_CONTROLS: Auto mixes pad and keyboard; Keyboard emulates a pad with keys; Gamepad reads Xbox pads; DualSense reads a DualSense directly.",
                    {QStringLiteral("Default (Auto)"), QStringLiteral("Keyboard"), QStringLiteral("Gamepad"), QStringLiteral("DualSense")},
                    {QString(), QStringLiteral("keyboard"), QStringLiteral("gamepad"), QStringLiteral("dualsense")}, "DARNER_CONTROLS")};
    dn.cacheDir = QStringLiteral("{runnerDir}/cache");
    // preload: every shader of the title translated, then every pipeline earlier runs created, then
    // what loading needs stored in the pipeline library; stopped, the next one goes on from there
    dn.precache = {{{QStringLiteral("preload")}, QStringLiteral("darner-preload"), false,
                    RunnerSpec::PrecacheCancel::Kill, {}, {}, {}}};
    dn.precacheNote = QStringLiteral("Translates every shader of the game, then builds the pipelines earlier runs recorded. A first preload takes a long time; stopped, the next one goes on from there.");
    dn.precacheMethod = QStringLiteral("darner.exe preload");
    // VIctory-NVIDIA's F1 choices (resolution, DLSS, frame generation, controls...) under their new names
    dn.carrySettings = {{QStringLiteral("victory-nvidia"), QStringLiteral("victory-settings.txt"), QStringLiteral("darner-settings.txt"),
                         QStringLiteral("VICTORY_"), QStringLiteral("DARNER_")}};

    // VIctory-NVIDIA's GitHub repository answers HTTP 451 since 2026-12-01, so its release can no
    // longer be downloaded: Darner takes its place. A copy already installed keeps running.
    RunnerSpec nv;
    nv.id = QStringLiteral("victory-nvidia");
    nv.name = QStringLiteral("VIctory-NVIDIA");
    nv.repo = QStringLiteral("trustno1-coder/VIctory-NVIDIA");
    nv.badge = QStringLiteral("NVIDIA RTX");
    nv.recommendFor = RunnerSpec::Vendor::Nvidia;
    nv.recommendWhy = QStringLiteral("VIctory-NVIDIA is tuned for NVIDIA RTX GPUs");
    nv.summary = QStringLiteral("VIctory fork for NVIDIA RTX, with DLSS and optional frame generation. Replaced by Darner.");
    nv.licence = QStringLiteral("GPL-3.0");
    nv.note = QStringLiteral("Starts in Series S mode. DLSS needs NVIDIA's files, which this release does not include. "
                             "The runner can fetch optional graphics components itself, including the Direct3D 12 runtime on Windows 10. "
                             "Its GitHub release is no longer available: Darner, the same project under its new name, replaces it. A copy already installed keeps working.");
    nv.replacedBy = dn.id;
    nv.windowsOnly = true;
    // The prebuilt executable asks Windows for the Agility SDK from D3D12 beside it. Provision that
    // folder during install/update as well as at Play, so a warm-up never starts on Windows 10's
    // shader-model-6.5 inbox runtime.
    nv.runtimeFile = QStringLiteral("D3D12/D3D12Core.dll");
    nv.runtimeFetchArgs = {QStringLiteral("get-d3d12")};
    nv.runtimeHint = QStringLiteral("Run victory.exe get-d3d12 in the D3D12 folder named above, or put Microsoft's D3D12Core.dll there. "
                                    "The fork's getter fetches the Agility SDK version it was tested with (1.614.1).");
    nv.install = RunnerSpec::Install::ReleaseAsset;
    nv.releaseTag = QStringLiteral("v2026.11.30.03");
    nv.assetName = QStringLiteral("victory.exe");
    nv.assetSha256 = QStringLiteral("d178c927334740e0b49fdd81f0c12a332c29fe41c938ac5f6dd8412fcfea3711");
    nv.executable = nv.assetName;
    nv.launchArgs = {QStringLiteral("play"), QStringLiteral("{gameExe}"), QStringLiteral("--series-s")};
    nv.environment = {{QStringLiteral("VICTORY_HOME"), QStringLiteral("{runnerDir}")},
                      {QStringLiteral("VICTORY_GAME_DIR"), QStringLiteral("{gameExeDir}")},
                      {QStringLiteral("VICTORY_CACHE_DIR"), QStringLiteral("{runnerDir}/cache")},
                      {QStringLiteral("VICTORY_DATA_DIR"), QStringLiteral("{runnerDir}/data")},
                      {QStringLiteral("VICTORY_PIPELINE_BOOK"), QStringLiteral("1")},
                      {QStringLiteral("VICTORY_HOST_WAVE"), QStringLiteral("32")}};
    nv.clearEnvironment = {QStringLiteral("VICTORY_CONFIG"), QStringLiteral("VICTORY_KEYS")};
    // `victory play` clears every other VICTORY_* variable it was started with, so a switch has to be
    // an argument. Its F1 menu saves VICTORY_MENU_* choices to victory-settings.txt and reads them
    // over its own --fps/--dlss/--framegen flags, so only what wins over that file is offered here:
    // `--set` is applied after the saved choices (play.rs, settings()). DLSS and frame generation
    // stay in its F1 menu, which is where the file those two live in is written.
    nv.settings = {{QStringLiteral("fps"), QStringLiteral("Frame rate cap"),
                    QStringLiteral("VICTORY_FRAME_INTERVAL_US: the rate frames begin at, over whatever the F1 menu saved. 30 is the title's own rate."),
                    {QStringLiteral("Default (no cap)"), QStringLiteral("30"), QStringLiteral("60"), QStringLiteral("120")},
                    {QString(), QStringLiteral("33333"), QStringLiteral("16667"), QStringLiteral("8333")},
                    {}, {QStringLiteral("--set"), QStringLiteral("VICTORY_FRAME_INTERVAL_US={value}")}}};
    nv.cacheDir = QStringLiteral("{runnerDir}/cache");
    nv.precache = {{{QStringLiteral("warm")}, QStringLiteral("victory-warm"), false,
                    RunnerSpec::PrecacheCancel::Kill, QStringLiteral("Building pipelines"),
                    {QStringLiteral("{cacheDir}/pipelines/known-pipelines.bin")},
                    QStringLiteral("Play once with VIctory-NVIDIA to record pipelines, then warm up.")}};
    nv.precacheNote = QStringLiteral("Builds pipelines recorded while playing with VIctory-NVIDIA. Play once before starting a pre-cache.");
    nv.precacheMethod = QStringLiteral("victory.exe warm");
    list << sb << dn << nv << k << pc;

    RunnerSpec xv;
    xv.id = QStringLiteral("xvalkyrie");
    xv.name = QStringLiteral("XValkyrie");
    xv.repo = QStringLiteral("sammwyy/xvalkyrie");
    xv.badge = QStringLiteral("Experimental");
    xv.summary = QStringLiteral("Xbox One and Series compatibility layer. GTA VI playability has not been verified.");
    xv.licence = QStringLiteral("GPL-3.0");
    xv.windowsOnly = true;
    xv.install = RunnerSpec::Install::ReleaseAsset;
    xv.releaseTag = QStringLiteral("0.1.0");
    xv.assetName = QStringLiteral("XValkyrie-Win-x86_64-Portable.zip");
    xv.assetSha256 = QStringLiteral("ca819a7ae293a23e95059b5323a4cf3c88c2fde2b2c951a192eaf9b9f89864c6");
    xv.executable = QStringLiteral("xvboot.exe");
    // `xvboot exec TITLE [--mute] [--backend B] [--api A] [--console MODEL] [--fullscreen MODE]
    // [--set SECTION.KEY=VALUE] ...`: each flag overrides its window's saved settings (config.ini and the
    // profile) for that run only, so a choice left at its default passes nothing and the saved one
    // applies. The game's console is passed; the network mode is always offline (its default is
    // xbox_live, which sends a title's other web requests to the real network).
    xv.launchArgs = {QStringLiteral("exec"), QStringLiteral("{gameExe}"), QStringLiteral("--console"), QStringLiteral("{consoleModel}"),
                     QStringLiteral("--set"), QStringLiteral("console.network_mode=offline")};
    xv.options = {{QStringLiteral("mute"), QStringLiteral("Mute"), QStringLiteral("Runs the game without sound (--mute)."), false, {}, {QStringLiteral("--mute")}}};
    // --api, not --backend: a Graphics API saved in its window beats --backend, and --api beats both
    // (backend.cpp, effective_backend). The key stays "backend", so choices made before keep working.
    xv.settings = {{QStringLiteral("backend"), QStringLiteral("Graphics API"),
                    QStringLiteral("--api: overrides both Graphics choices in XValkyrie's own Options for this game's runs. "
                                   "Without it, what was saved there applies (Direct3D 11 if nothing was)."),
                    {QStringLiteral("Default (its own window's choice)"), QStringLiteral("Direct3D 11"), QStringLiteral("Direct3D 12"), QStringLiteral("Vulkan")},
                    {QString(), QStringLiteral("d3d11"), QStringLiteral("d3d12"), QStringLiteral("vulkan")},
                    {}, {QStringLiteral("--api"), QStringLiteral("{value}")}},
                   {QStringLiteral("fullscreen"), QStringLiteral("F11 full screen"),
                    QStringLiteral("--fullscreen: what F11 does, borderless (the window as large as the display) or native (the display handed to the game). "
                                   "Without it, its own window's choice applies (borderless if nothing was saved)."),
                    {QStringLiteral("Default (its own window's choice)"), QStringLiteral("Borderless"), QStringLiteral("Native")},
                    {QString(), QStringLiteral("borderless"), QStringLiteral("native")},
                    {}, {QStringLiteral("--fullscreen"), QStringLiteral("{value}")}}};
    list << xv;

    RunnerSpec os;
    os.id = QStringLiteral("openscarlett");
    os.name = QStringLiteral("OpenScarlett");
    os.repo = QStringLiteral("californiaAlmonds/OpenScarlett");
    os.badge = QStringLiteral("Experimental");
    os.summary = QStringLiteral("Early alpha for Xbox Series titles. GTA VI playability has not been verified.");
    os.licence = QStringLiteral("MIT");
    os.windowsOnly = true;
    os.install = RunnerSpec::Install::ReleaseAsset;
    os.releaseTag = QStringLiteral("v0.6.0-alpha");
    os.assetName = QStringLiteral("OpenScarlett-v0.6.0-alpha-win64.zip");
    os.assetSha256 = QStringLiteral("9d846a59db9cd2d87d9f531ff2d45b2ddb4b7bf0a6a9a47b3c907769e9090c14");
    os.executable = QStringLiteral("openscarlett.exe");
    // `run <title> [--backend d3d12|vulkan]`: Direct3D 12 unless the backend is named. It reads the
    // console from OPENSCARLETT_CONSOLE_TYPE (lockhart/anaconda), so the game's own console reaches it.
    os.launchArgs = {QStringLiteral("run"), QStringLiteral("{gameExe}")};
    // Its shader cache defaults to %TEMP%, so it goes in the runner's own folder, as every other runner's
    // does. Its saves (S:) stay where it keeps them, beside its executable: moving them would hide the
    // progress already made there. The title inherits run's environment.
    os.environment = {{QStringLiteral("OPENSCARLETT_CONSOLE_TYPE"), QStringLiteral("{consoleType}")},
                      {QStringLiteral("OPENSCARLETT_SHADER_CACHE"), QStringLiteral("{runnerDir}/cache")}};
    os.cacheDir = QStringLiteral("{runnerDir}/cache");
    // OPENSCARLETT_ASYNC_PSO is not offered: a pipeline made before its shader compiles keeps a stand-in that
    // draws nothing for the rest of the run (shader_cache.cpp), so a stray one is kept out too
    os.clearEnvironment = {QStringLiteral("OPENSCARLETT_FCAP"), QStringLiteral("OPENSCARLETT_AUDIO_NULL"), QStringLiteral("OPENSCARLETT_ASYNC_PSO")};
    os.options = {{QStringLiteral("nullAudio"), QStringLiteral("No audio device"),
                   QStringLiteral("Runs the game silent without opening an audio device (OPENSCARLETT_AUDIO_NULL). Try it if a game stops at start-up on audio."), false,
                   {{QStringLiteral("OPENSCARLETT_AUDIO_NULL"), QStringLiteral("1")}}}};
    os.settings = {{QStringLiteral("backend"), QStringLiteral("GPU backend"),
                    QStringLiteral("--backend: Direct3D 12 unless named. Vulkan is the alternative its own release ships."),
                    {QStringLiteral("Default (Direct3D 12)"), QStringLiteral("Direct3D 12"), QStringLiteral("Vulkan")},
                    {QString(), QStringLiteral("d3d12"), QStringLiteral("vulkan")},
                    {}, {QStringLiteral("--backend"), QStringLiteral("{value}")}},
                   {QStringLiteral("fpsCap"), QStringLiteral("Frame-rate cap"),
                    QStringLiteral("OPENSCARLETT_FCAP: holds the game to this many frames a second. Default keeps the game's own pace."),
                    {QStringLiteral("Default (the game's pace)"), QStringLiteral("30"), QStringLiteral("60"), QStringLiteral("Uncapped")},
                    {QString(), QStringLiteral("30"), QStringLiteral("60"), QStringLiteral("0")},
                    QStringLiteral("OPENSCARLETT_FCAP"), {}}};
    list << os;

    // codec_d's cool_fox at f4b48ad (tree 832b1ea), audited 2026-11-26: avatarmanz's VIctory 7900 XTX
    // plus six commits for a 32 GB RTX 5090 box. The GitHub original is gone, so three copies of the
    // same commit are tried in turn and the commit and tree ids are checked. Built from source only:
    // never its README's prebuilt exe or its Play-VIctory.cmd, whose environment (lines 20-37, less the
    // ambient light, which is a switch here) is set below. It reads paths from the environment and
    // no config file, and VICTORY_KEYS (scripted key presses) is never passed on.
    RunnerSpec f;
    f.id = QStringLiteral("coolfox");
    f.name = QStringLiteral("cool_fox (codec_d)");
    // codec-d/cool_fox is gone from GitHub (HTTP 404): its home is now the copy on git.gtahub.st
    f.forge = QStringLiteral("https://git.gtahub.st");
    f.repo = QStringLiteral("github/codec-d--cool_fox");
    f.author = QStringLiteral("codec-d");
    f.badge = QStringLiteral("NVIDIA \u00B7 tuned on RTX 5090 (32 GB RAM)");
    f.summary = QStringLiteral("VIctory fork tuned on a GeForce RTX 5090 with 32 GB of RAM; 64 GB recommended.");
    f.licence = QStringLiteral("GPL-3.0");
    f.note = QStringLiteral("cool_fox reports the game's licence as active. It signs the DXIL it makes without validating it, and skips some of the "
                            "title's ray-tracing shaders by name. It always runs the game as a Series S, whatever the game's console setting. "
                            "Its GitHub repository was deleted; XSEmu Launcher builds the audited commit. Needs 32 GB of RAM.");
    f.windowsOnly = true;
    f.install = RunnerSpec::Install::BuildFromSource;
    f.commit = QStringLiteral("f4b48ad766ddbec1a1867022cd42f7645b0dd55e");
    f.tree = QStringLiteral("832b1ea59576e5e2688d49c2530b67f0efae43bc");
    f.remotes = {QStringLiteral("https://github.com/cputroll/cgbj-reupload.git"), f.cloneUrl(), QStringLiteral("https://github.com/DoubleGhosty/cool_fox.git"),
                 QStringLiteral("https://git.gtahub.st/github/DoubleGhosty--cool_fox.git")};
    f.toolchains = {QStringLiteral("git"), QStringLiteral("msvc"), QStringLiteral("rust")};
    f.buildSteps = {{QStringLiteral("cargo"), QStringLiteral("build"), QStringLiteral("--release"), QStringLiteral("--locked"), QStringLiteral("-p"), QStringLiteral("victory")}};
    f.artifacts = {{QStringLiteral("release/victory.exe"), QStringLiteral("victory.exe")}};
    f.executable = QStringLiteral("victory.exe");
    f.buildNote = QStringLiteral("cool_fox is built from source on this PC, from a commit that was checked for malware. It needs Git, Rust and the Visual Studio C++ build tools (installed if missing) and can take a while; build times have not been measured yet.");
    f.launchArgs = {QStringLiteral("run"), QStringLiteral("{gameExe}"), QStringLiteral("--console"), QStringLiteral("series-s"), QStringLiteral("--execute")};
    f.environment = {{QStringLiteral("VICTORY_GAME_DIR"), QStringLiteral("{gameDir}")},
                     {QStringLiteral("VICTORY_CACHE_DIR"), QStringLiteral("{runnerDir}/cache")},
                     {QStringLiteral("VICTORY_DATA_DIR"), QStringLiteral("{runnerDir}/data")},
                     {QStringLiteral("VICTORY_LOG"), QStringLiteral("warn")},
                     {QStringLiteral("VICTORY_PIPELINE_BOOK"), QStringLiteral("1")}};
    for (const auto& [name, value] : QList<QPair<const char*, const char*>>{
             {"TEXTURE_NO_WAIT", "1"}, {"RELAY", "2"}, {"WIDE_BACK", "1"}, {"CARD_REHASH_RUNS", "1"}, {"JOIN_COPIES", "1"}, {"INDIRECT_WINDOW", "1"},
             {"RELAY_COPY", "1"}, {"CARD_STEPS", "2"}, {"INDIRECT_BATCH", "2"}, {"MAP_THREADS", "1"}, {"CARD_AWAKE", "1"}, {"SHOW_AFTER", "1"},
             {"THIN", "1"}, {"JOIN_PARTS", "8"}, {"UPLOAD_AHEAD", "1"}, {"LEVELS_ON_DEMAND", "1"}, {"CARD_BUFFERS_MIN_KB", "64"}})
        f.environment << qMakePair(QStringLiteral("VICTORY_") + QLatin1String(name), QString::fromLatin1(value));
    f.clearEnvironment = {QStringLiteral("VICTORY_KEYS"), QStringLiteral("VICTORY_CONFIG"), QStringLiteral("VICTORY_AMBIENT"), QStringLiteral("VICTORY_AMBIENT_AIR")};
    // Play-VIctory.cmd:18,32 sets the light on every run, so it is on unless switched off. Ray tracing is
    // upstream play.ps1's -RayTracing (VICTORY_BVH_BUILDER, pipeline.rs:333), which its README still names.
    f.options = {{QStringLiteral("ambient"), QStringLiteral("Author's ambient light"),
                  QStringLiteral("The stand-in light codec_d plays with (VICTORY_AMBIENT=0.8, VICTORY_AMBIENT_AIR=1.5), as its Play-VIctory.cmd sets on every run. "
                                 "Off, rooms with no lamp are black. Not the game's own lighting."),
                  true,
                  {{QStringLiteral("VICTORY_AMBIENT"), QStringLiteral("0.8")}, {QStringLiteral("VICTORY_AMBIENT_AIR"), QStringLiteral("1.5")}}},
                 {QStringLiteral("rayTracing"), QStringLiteral("Ray tracing"),
                  QStringLiteral("The title's own ray-traced indirect light (VICTORY_BVH_BUILDER=1): lit interiors, about a third slower, and this fork skips some of its ray-tracing shaders. "
                                 "The light estimate turns itself off while it runs."),
                  false,
                  {{QStringLiteral("VICTORY_BVH_BUILDER"), QStringLiteral("1")}}}};
    // its environment's VICTORY_LEVELS_ON_DEMAND=1 (Play-VIctory.cmd:36; tiles.rs:81 wants "1") and the
    // window cap of lifecycle.rs:182, per game
    f.settings = {{QStringLiteral("textures"), QStringLiteral("Texture loading"),
                   QStringLiteral("VICTORY_LEVELS_ON_DEMAND: its launcher fetches detail levels as they are shown (less VRAM). All detail is sharper and needs more card memory."),
                   {QStringLiteral("Default (on demand)"), QStringLiteral("All detail")},
                   {QString(), QStringLiteral("0")},
                   QStringLiteral("VICTORY_LEVELS_ON_DEMAND"), {}},
                  {QStringLiteral("windowMax"), QStringLiteral("Window size limit"),
                   QStringLiteral("VICTORY_WINDOW_MAX: the largest size the game's window opens at; the picture keeps the size the title renders at."),
                   {QStringLiteral("Default (fits the screen)"), QStringLiteral("1280x720"), QStringLiteral("1920x1080"), QStringLiteral("2560x1440")},
                   {QString(), QStringLiteral("1280x720"), QStringLiteral("1920x1080"), QStringLiteral("2560x1440")},
                   QStringLiteral("VICTORY_WINDOW_MAX"), {}}};
    f.precache = {{{QStringLiteral("shaders"), QStringLiteral("--jobs"), QStringLiteral("{jobs}"), QStringLiteral("{gameDir}")}, QStringLiteral("coolfox-shaders"), false,
                   RunnerSpec::PrecacheCancel::Kill, QStringLiteral("Translating shaders")},
                  {{QStringLiteral("warm"), QStringLiteral("--used"), QStringLiteral("--jobs"), QStringLiteral("{jobs}")}, QStringLiteral("victory-warm"), false,
                   RunnerSpec::PrecacheCancel::Kill, QStringLiteral("Building pipelines"), {QStringLiteral("{cacheDir}/pipelines/known-pipelines.bin")},
                   QStringLiteral("Play once with cool_fox to record pipelines; the next warm-up builds them.")}};
    f.precacheNote = QStringLiteral("Translates every shader in the game (about 26,000), then builds the pipelines earlier runs drew with.");
    f.precacheMethod = QStringLiteral("Shaders + warm --used");
    f.recommendMinRamBytes = 32ULL * 1024 * 1024 * 1024;
    f.cacheDir = QStringLiteral("{runnerDir}/cache");
    f.stop = RunnerSpec::Stop::SysCommandClose;
    f.stopGraceMs = 5000;
    f.embed = RunnerSpec::Embed::Docked;
    list << f;

    // ProjectLeonida/mandy (the continuation of ItsNotRexed/Leonida, with its full history): GTA VI's
    // Xbox Series build loaded and run natively, its graphics programs translated for Direct3D 12. The
    // playable program is the d3d12/ cargo workspace (leonida.exe, from trustno1-coder/VIctory-NVIDIA
    // and the VIctory forks). Build.bat/make_game.py is the separate shader-and-asset pipeline (about
    // 400 GB of work space, Python 3.12+, the .NET 8 SDK, the Vulkan SDK, LLVM, and the
    // third_party/rpf9-explorer submodule) and is not needed to play: its own README says so, and the
    // runtime translates the game's shaders itself. So the runner builds d3d12/ alone, from the
    // checkout root with --manifest-path (the launcher runs build steps there, and cargo does not read
    // the d3d12/rust-toolchain.toml pin from outside it: this builds with the launcher's Rust stable).
    RunnerSpec m;
    m.id = QStringLiteral("mandy");
    m.name = QStringLiteral("Mandy");
    m.repo = QStringLiteral("ProjectLeonida/mandy");
    m.badge = QStringLiteral("Direct3D 12 \u00B7 tuned on RTX 4060 Ti");
    m.summary = QStringLiteral("Leonida continued: the open world at 16-18 frames a second on its author's RTX 4060 Ti.");
    m.licence = QStringLiteral("GPL-3.0");
    m.note = QStringLiteral("Plays your own dump of the Xbox Series package (1.0.2.1); it never bundles, downloads or points at game files, and nothing goes online. "
                            "The first setup is a long build, and its first start translates every shader in the game before the title runs. "
                            "On Windows 10, copy the Direct3D 12 runtime from its own d3d12\\Get-D3D12.cmd into a D3D12 folder beside leonida.exe first: Windows 10's "
                            "own Direct3D 12 refuses the game's shader model 6.6 pipelines, and this launcher does not fetch it.");
    m.windowsOnly = true;
    m.install = RunnerSpec::Install::BuildFromSource;
    // Windows 10's own Direct3D 12 stops at shader model 6.5 and refuses its translated pipelines; its
    // own Get-D3D12.cmd fetches Microsoft's Agility runtime into this folder (-To takes the folder)
    m.runtimeFile = QStringLiteral("D3D12/D3D12Core.dll");
    m.runtimeHint = QStringLiteral("Run its own d3d12\\Get-D3D12.cmd -To the D3D12 folder named above once (it fetches Microsoft's runtime, about 22 MB), "
                                   "or copy that folder from a PC that already has it.");
    m.commit = QStringLiteral("b589e0fe0b627cb39402c30d60a7b17da66e8023");
    m.tree = QStringLiteral("f64cf5171ad3c9d6e51bda77796e2b21f31318ff");
    // GitHub first; the git.gtahub.st copy (under the repository's former name) carries the same commit
    m.remotes = {m.cloneUrl(), QStringLiteral("https://git.gtahub.st/github/ubiquitarianism--leonida.git")};
    m.toolchains = {QStringLiteral("git"), QStringLiteral("msvc"), QStringLiteral("rust")};
    m.buildSteps = {{QStringLiteral("cargo"), QStringLiteral("build"), QStringLiteral("--locked"), QStringLiteral("--profile"), QStringLiteral("diag"),
                     QStringLiteral("-p"), QStringLiteral("leonida"), QStringLiteral("--features"), QStringLiteral("diagnostics,mimalloc"),
                     QStringLiteral("--manifest-path"), QStringLiteral("d3d12/Cargo.toml")}};
    m.artifacts = {{QStringLiteral("diag/leonida.exe"), QStringLiteral("leonida.exe")}};
    m.executable = QStringLiteral("leonida.exe");
    m.buildNote = QStringLiteral("Mandy is built from source on this PC: the first setup compiles its Direct3D 12 runtime (a long build) and needs Git, Rust and the "
                                 "Visual Studio C++ build tools (installed if missing). Build and shader-translation times have not been measured yet.");
    m.launchArgs = {QStringLiteral("run"), QStringLiteral("{gameExe}"), QStringLiteral("--execute"), QStringLiteral("--console"), QStringLiteral("{console}")};
    m.environment = {{QStringLiteral("LEONIDA_CONFIG"), QStringLiteral("{runnerDir}/data/leonida.toml")},
                     {QStringLiteral("LEONIDA_GAME_DIR"), QStringLiteral("{gameDir}")},
                     {QStringLiteral("LEONIDA_CACHE_DIR"), QStringLiteral("{runnerDir}/cache")},
                     {QStringLiteral("LEONIDA_DATA_DIR"), QStringLiteral("{runnerDir}/data")},
                     // runs with it write every pipeline the title creates, which `warm --used` reads
                     {QStringLiteral("LEONIDA_PIPELINE_BOOK"), QStringLiteral("1")}};
    m.clearEnvironment = {QStringLiteral("VICTORY_CONFIG"), QStringLiteral("VICTORY_KEYS"), QStringLiteral("LEONIDA_RELAY"), QStringLiteral("LEONIDA_CARD_STEPS"),
                          QStringLiteral("LEONIDA_VIPATCH_NO_VIGNETTE"), QStringLiteral("LEONIDA_FPS_CAP"), QStringLiteral("LEONIDA_ASPECT")};
    // switches of its play-nvidia.ps1 and F1 menu that hold on their own, at leonida.exe's defaults;
    // leonida.exe never reads the file the F1 menu saves, so these are not overridden by it
    m.options = {{QStringLiteral("quality"), QStringLiteral("Fewer stretched bodies"),
                  QStringLiteral("Mandy's -Quality: fewer stretched or jumping bodies, slower (LEONIDA_RELAY=1, LEONIDA_CARD_STEPS=0)."), false,
                  {{QStringLiteral("LEONIDA_RELAY"), QStringLiteral("1")}, {QStringLiteral("LEONIDA_CARD_STEPS"), QStringLiteral("0")}}},
                 {QStringLiteral("noVignette"), QStringLiteral("No vignette"),
                  QStringLiteral("Removes the dark screen edges when aiming or driving fast (LEONIDA_VIPATCH_NO_VIGNETTE)."), false,
                  {{QStringLiteral("LEONIDA_VIPATCH_NO_VIGNETTE"), QStringLiteral("1")}}}};
    m.settings = {{QStringLiteral("fpsCap"), QStringLiteral("Frame-rate cap"),
                   QStringLiteral("LEONIDA_FPS_CAP: the frame-rate cap the game starts with. The F1 menu can still change it while playing."),
                   {QStringLiteral("Default (60)"), QStringLiteral("30"), QStringLiteral("120"), QStringLiteral("Uncapped")},
                   {QString(), QStringLiteral("30"), QStringLiteral("120"), QStringLiteral("0")},
                   QStringLiteral("LEONIDA_FPS_CAP"), {}},
                  {QStringLiteral("aspect"), QStringLiteral("Window shape"),
                   QStringLiteral("LEONIDA_ASPECT: the window's shape. The game still draws 16:9, shown with black bars."),
                   {QStringLiteral("Default (16:9)"), QStringLiteral("21:9"), QStringLiteral("32:9"), QStringLiteral("The screen's")},
                   {QString(), QStringLiteral("21:9"), QStringLiteral("32:9"), QStringLiteral("auto")},
                   QStringLiteral("LEONIDA_ASPECT"), {}}};
    m.configFile = QStringLiteral("{runnerDir}/data/leonida.toml");
    m.configPaths = {{QStringLiteral("game_dir"), QStringLiteral("{gameDir}"), false},
                     {QStringLiteral("cache_dir"), QStringLiteral("{runnerDir}/cache"), true},
                     {QStringLiteral("data_dir"), QStringLiteral("{runnerDir}/data"), true}};
    // its script translates shaders.rpf when that file is beside the executable and the game's folder
    // otherwise; the folder always works, and a step that needed the archive would stop the warm-up
    // and with it the pipelines after it
    m.precache = {{{QStringLiteral("shaders"), QStringLiteral("--jobs"), QStringLiteral("{jobs}"), QStringLiteral("{gameDir}")}, QStringLiteral("victory-shaders"), false,
                   RunnerSpec::PrecacheCancel::Kill, QStringLiteral("Translating shaders")},
                  {{QStringLiteral("warm"), QStringLiteral("--used"), QStringLiteral("--jobs"), QStringLiteral("{jobs}")}, QStringLiteral("victory-warm"), false,
                   RunnerSpec::PrecacheCancel::Kill, QStringLiteral("Building pipelines"),
                   {QStringLiteral("{cacheDir}/pipelines/known-pipelines.bin")},
                   QStringLiteral("Play once with Mandy to record pipelines; the next warm-up builds them.")}};
    m.precacheMethod = QStringLiteral("Shaders + warm --used");
    m.precacheNote = QStringLiteral("Translates every shader in the game, then builds the pipelines earlier runs drew with, so the title starts seconds after instead of minutes.");
    m.cacheDir = QStringLiteral("{runnerDir}/cache");
    m.stop = RunnerSpec::Stop::CloseWindow;
    m.stopGraceMs = 10000;
    m.embed = RunnerSpec::Embed::Docked;
    list << m;

    // vix0e0e/VIctory-LITE (v5.3, built on codec-d/cool_fox): the same VIctory runtime tuned for a
    // 4 GB VRAM and 16 GB RAM PC. It publishes no releases, so it is built from the pinned commit. The
    // environment is the profile its Play-4GB-VRAM.cmd sets (its author measured 6.9 frames a second on
    // a GTX 1650 4 GB); the four switches below are the ones players change, and a game's choice
    // replaces the script's value. Its own warning: mesh shaders are required (GTX 16xx and later).
    const QList<QPair<QString, QString>> liteProfile = {
        {QStringLiteral("VICTORY_DYNAMIC_SLOTS"), QStringLiteral("524288")},
        {QStringLiteral("VICTORY_TEXTURE_STAGE_MB"), QStringLiteral("256")},
        {QStringLiteral("VICTORY_CARD_BUFFERS_MB"), QStringLiteral("512")},
        {QStringLiteral("VICTORY_WINDOW_IDLE_MS"), QStringLiteral("2000")},
        {QStringLiteral("VICTORY_SEND_SPARE_MB"), QStringLiteral("32")},
        {QStringLiteral("VICTORY_DISPLAY_MODE"), QStringLiteral("1920x1080")},
        {QStringLiteral("VICTORY_RENDER_SCALE"), QStringLiteral("0.5")},
        {QStringLiteral("VICTORY_OWN_UPSCALER"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_TEXTURE_MAX_DIM"), QStringLiteral("512")},
        {QStringLiteral("VICTORY_TEXTURE_MAX_DIM_AUX"), QStringLiteral("256")},
        {QStringLiteral("VICTORY_TEXTURE_DROP_MIPS"), QStringLiteral("0")},
        {QStringLiteral("VICTORY_TEXTURE_PRESSURE_CAP"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_TEXTURE_ROOM_PERCENT"), QStringLiteral("94")},
        {QStringLiteral("VICTORY_CARD_ROOM_FOR_TARGETS_MB"), QStringLiteral("1024")},
        {QStringLiteral("VICTORY_CARD_BUFFERS_MIN_KB"), QStringLiteral("64")},
        {QStringLiteral("VICTORY_CARD_WINDOWS_MB"), QStringLiteral("0")},
        {QStringLiteral("VICTORY_MEMORY_CARD_MB"), QStringLiteral("0")},
        {QStringLiteral("VICTORY_WINDOW_KB"), QStringLiteral("512")},
        {QStringLiteral("VICTORY_WINDOW_TAILS"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_POOL_BLOCK_MB"), QStringLiteral("4")},
        {QStringLiteral("VICTORY_POOL_MAX_KB"), QStringLiteral("512")},
        {QStringLiteral("VICTORY_TARGET_SWEEP"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_LIBRARY_IDLE_MS"), QStringLiteral("120000")},
        {QStringLiteral("VICTORY_SNAPSHOT_POOL_MB"), QStringLiteral("128")},
        {QStringLiteral("VICTORY_EXACT_TRIM"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_DSTORAGE_RAM_ACCOUNTING"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_SCRATCH_SPARE_MB"), QStringLiteral("32")},
        {QStringLiteral("VICTORY_POOL_IDLE_BLOCKS"), QStringLiteral("2")},
        {QStringLiteral("VICTORY_STAGING_SPARES"), QStringLiteral("2")},
        {QStringLiteral("VICTORY_STAGING_PACK"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_TILE_IDLE_RELEASE"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_KEEP_FREED"), QStringLiteral("0")},
        {QStringLiteral("VICTORY_BURY_LAG"), QStringLiteral("8")},
        {QStringLiteral("VICTORY_RIPE_BLOCKS"), QStringLiteral("0")},
        {QStringLiteral("VICTORY_TEXTURE_STAGE_MS"), QStringLiteral("450")},
        {QStringLiteral("VICTORY_EARLY_TEXTURES_MS"), QStringLiteral("100")},
        {QStringLiteral("VICTORY_MAP_THREADS"), QStringLiteral("auto")},
        {QStringLiteral("VICTORY_UPLOAD_AHEAD"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_SHOW_AFTER"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_LEVELS_ON_DEMAND"), QStringLiteral("0")},
        {QStringLiteral("VICTORY_TEXTURE_NO_WAIT"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_TEXTURE_BACK"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_NO_WATCHDOG"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_BVH_MISS"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_PIPELINE_WAIT_MS"), QStringLiteral("5000")},
        {QStringLiteral("VICTORY_PIPELINE_WORKERS"), QStringLiteral("10")},
        {QStringLiteral("VICTORY_PIPELINE_LOWEST"), QStringLiteral("0")},
        {QStringLiteral("VICTORY_RELAY"), QStringLiteral("2")},
        {QStringLiteral("VICTORY_CARD_STEPS"), QStringLiteral("2")},
        {QStringLiteral("VICTORY_WIDE_BACK"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_CARD_REHASH_RUNS"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_JOIN_COPIES"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_JOIN_BARRIERS"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_INDIRECT_WINDOW"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_RELAY_COPY"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_INDIRECT_BATCH"), QStringLiteral("2")},
        {QStringLiteral("VICTORY_CARD_AWAKE"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_MAX_ANISO"), QStringLiteral("4")},
        {QStringLiteral("VICTORY_WC_NO_BACK"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_WC_NO_BACK_MIN_KB"), QStringLiteral("1024")},
        {QStringLiteral("VICTORY_THIN"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_JOIN_PARTS"), QStringLiteral("8")},
        {QStringLiteral("VICTORY_PORT_CONSTANTS"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_KBM_GTA"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_HELPER_PRIORITY"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_RAW_VIEW_CLAMP"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_VRAM_STATS"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_SKIP_PIPELINES"), QStringLiteral("02384a60fda6f2d0,731a39171b568298,6b39336022e5e663,81dc252c4d183e30,ced45910ad577dcb,2cb480030989538a,207bf7d2f14a87e6,3cf39f4495b908d0,c7aef9c89f12051f,cb90a66c7fe122aa,96d1ef386a0ddcfb,ca2c77616107b128,822e62ded676ef45,c7213dc64c67638b,d28b4922384831fe,cd34b8dd52ee5c0c,9db486cee396e315,82a2ad6d07417d36,827b309e779552d7,90a0692af4320129,9ffcaff533995118,904e7a51e3fab26c,b8e420aac4197681,dd24ff46af3ae6ee,60b09004fef7f2f1,8f9eb68d0c6dd5cf,71ab19b0a4669299,d3022ba8427bc72c,77edaab306206e9a,4518151afe8c6c09,c968414adaaeb93d,e06a21f3cea46973,b5a672a450b321e2,f16876929fa64f9f,878933b499cfa14d,75bd00da58a1615c,023439f44041b689,aff8936db59182b7,a567b9ef845fb680,409e2cddc90b6d0d,952fd529dd779b27,1a77e876755eff12,64fe9fa3cb71d57f,ce33eeaaf36bce05,cfd83392ec9ae408,3592426e3e9142d8,4a1a6cda9de2974b,14264103296aa43a")},
        {QStringLiteral("VICTORY_AMBIENT"), QStringLiteral("1.0")},
        {QStringLiteral("VICTORY_AMBIENT_FLOOR"), QStringLiteral("0.05")},
        {QStringLiteral("VICTORY_AMBIENT_ONCE"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_AMBIENT_SHADE"), QStringLiteral("0.5,0.5")},
        {QStringLiteral("VICTORY_AMBIENT_AIR"), QStringLiteral("2.0")},
        {QStringLiteral("VICTORY_AMBIENT_MOST"), QStringLiteral("3")},
        {QStringLiteral("VICTORY_AMBIENT_SPECULAR"), QStringLiteral("1.0")},
        {QStringLiteral("VICTORY_SHADOW_LIFT"), QStringLiteral("0.8")},
        {QStringLiteral("VICTORY_SHARPEN"), QStringLiteral("0.55")},
        {QStringLiteral("VICTORY_LOG"), QStringLiteral("warn")},
    };
    RunnerSpec lite;
    lite.id = QStringLiteral("victory-lite");
    lite.name = QStringLiteral("VIctory-LITE");
    lite.repo = QStringLiteral("vix0e0e/VIctory-LITE");
    lite.badge = QStringLiteral("Low VRAM \u00B7 4 GB card");
    // a low-VRAM card picks this one whatever its vendor: the other forks are full-size forks
    lite.recommendFor = RunnerSpec::Vendor::Any;
    lite.recommendMinVramBytes = 2ULL * 1024 * 1024 * 1024;
    lite.recommendMaxVramBytes = 6ULL * 1024 * 1024 * 1024;
    // its own README asks for 16 GB of RAM; a 16 GB PC reports about 15 to 16 GB of usable memory,
    // so the bar is 14 GiB rather than a number only a 32 GB PC would meet
    lite.recommendMinRamBytes = 14ULL * 1024 * 1024 * 1024;
    lite.recommendNeedsMeshShaders = true;
    lite.recommendWhy = QStringLiteral("VIctory-LITE is tuned for a 4 GB VRAM, 16 GB RAM PC and needs hardware mesh shaders (GTX 16xx or later, RX 6000 or later, or Arc)");
    lite.summary = QStringLiteral("VIctory for 4 GB VRAM and 16 GB RAM PCs (GTX 16xx or later, RX 6000 or later, Arc): 1080p menus over a half-scale world.");
    lite.licence = QStringLiteral("GPL-3.0");
    lite.note = QStringLiteral("Plays your own dump; it never bundles, downloads or points at game files. The first setup is a long build, and its first start translates the game's shaders "
                               "(minutes with a black screen) unless you warm up first. Needs a GPU with hardware mesh shaders and shader model 6.6 (GTX 16xx, RTX 20xx and later, RX 6000 and later, or Arc). "
                               "Always runs the game as a Series S, as its own 4 GB launcher does. On Windows 10, put Microsoft's D3D12Core.dll (Agility SDK 1.620.2) in a D3D12 folder beside victory.exe first, "
                               "as its README's troubleshooting table says; this launcher does not place it.");
    lite.windowsOnly = true;
    lite.install = RunnerSpec::Install::BuildFromSource;
    lite.runtimeFile = QStringLiteral("D3D12/D3D12Core.dll");
    lite.runtimeHint = QStringLiteral("Put Microsoft's D3D12Core.dll (Agility SDK 1.620.2, from nuget.org) in the D3D12 folder named above, "
                                      "as its README's troubleshooting table says.");
    lite.commit = QStringLiteral("f702b8022a9f525787af5f804e97ec0b4cb2e5dd");
    lite.tree = QStringLiteral("9c5fa4aa2f5c9ef3510ef1fbe5cdc77918176d99");
    lite.remotes = {lite.cloneUrl(), QStringLiteral("https://git.gtahub.st/github/vix0e0e--VIctory-LITE.git")};
    lite.toolchains = {QStringLiteral("git"), QStringLiteral("msvc"), QStringLiteral("rust")};
    lite.buildSteps = {{QStringLiteral("cargo"), QStringLiteral("build"), QStringLiteral("--locked"), QStringLiteral("--release"), QStringLiteral("-p"), QStringLiteral("victory"),
                        QStringLiteral("--features"), QStringLiteral("diagnostics"), QStringLiteral("--bins"), QStringLiteral("--target"), QStringLiteral("x86_64-pc-windows-msvc")}};
    lite.artifacts = {{QStringLiteral("x86_64-pc-windows-msvc/release/victory.exe"), QStringLiteral("victory.exe")}};
    lite.executable = QStringLiteral("victory.exe");
    lite.buildNote = QStringLiteral("VIctory-LITE is built from source on this PC: the first setup compiles it (a long build) and needs Git, Rust and the Visual Studio C++ build tools "
                                    "(installed if missing). Build and first-start times have not been measured yet.");
    // its own 4 GB launcher always starts a Series S; declared here so the console row and the run log say so
    lite.consoleOnly = QStringLiteral("lockhart");
    lite.launchArgs = {QStringLiteral("run"), QStringLiteral("{gameExe}"), QStringLiteral("--console"), QStringLiteral("series-s"), QStringLiteral("--execute")};
    lite.environment = victoryEnvironment + QList<QPair<QString, QString>>{{QStringLiteral("VICTORY_GAME_DIR"), QStringLiteral("{gameDir}")}} + liteProfile;
    lite.configFile = QStringLiteral("{runnerDir}/data/victory.toml");
    lite.configPaths = victoryPaths;
    lite.settings = {{QStringLiteral("renderScale"), QStringLiteral("Render scale"),
                      QStringLiteral("VICTORY_RENDER_SCALE: how much of the picture the 3D world is drawn at (0.2 to 1.0); menus and loading screens stay at the display size. Sharper and slower as it grows."),
                      {QStringLiteral("Default (0.5)"), QStringLiteral("0.4"), QStringLiteral("0.75"), QStringLiteral("1.0 (full)")},
                      {QString(), QStringLiteral("0.4"), QStringLiteral("0.75"), QStringLiteral("1.0")},
                      QStringLiteral("VICTORY_RENDER_SCALE"), {}},
                     // no 1280x720: its README calls that "the 1280x720 display-mode trap" (README.md:9)
                     {QStringLiteral("displayMode"), QStringLiteral("Display size"),
                      QStringLiteral("VICTORY_DISPLAY_MODE: the screen size the game reports to the title. 1920x1080 keeps its menus and HUD at 1080p while the world draws at the render scale."),
                      {QStringLiteral("Default (1920x1080)"), QStringLiteral("2560x1440"), QStringLiteral("3840x2160")},
                      {QString(), QStringLiteral("2560x1440"), QStringLiteral("3840x2160")},
                      QStringLiteral("VICTORY_DISPLAY_MODE"), {}},
                     {QStringLiteral("textureMaxDim"), QStringLiteral("World texture cap"),
                      QStringLiteral("VICTORY_TEXTURE_MAX_DIM: the largest edge a BC world texture keeps, in pixels; 512 is its 4 GB default. Off loads them full size."),
                      {QStringLiteral("Default (512)"), QStringLiteral("256"), QStringLiteral("1024"), QStringLiteral("Off")},
                      {QString(), QStringLiteral("256"), QStringLiteral("1024"), QStringLiteral("0")},
                      QStringLiteral("VICTORY_TEXTURE_MAX_DIM"), {}},
                     {QStringLiteral("texturePressure"), QStringLiteral("VRAM pressure cap"),
                      QStringLiteral("VICTORY_TEXTURE_PRESSURE_CAP: at 90% of VRAM the world texture cap halves for a moment instead of a scene stall. On by default."),
                      {QStringLiteral("Default (on)"), QStringLiteral("Off")},
                      {QString(), QStringLiteral("0")},
                      QStringLiteral("VICTORY_TEXTURE_PRESSURE_CAP"), {}},
                     // the rest of what its README and Play-4GB-VRAM.cmd set, each a choice its sources read:
                     // compose.rs:90, sampler.rs:16, ambient.rs, gameinput.rs:152,165 and lifecycle.rs:182
                     {QStringLiteral("sharpen"), QStringLiteral("Sharpening"),
                      QStringLiteral("VICTORY_SHARPEN: contrast-adaptive sharpening on the 3D scene only; menus stay untouched."),
                      {QStringLiteral("Default (0.55)"), QStringLiteral("Off"), QStringLiteral("Light (0.3)"), QStringLiteral("Strong (0.8)")},
                      {QString(), QStringLiteral("0"), QStringLiteral("0.3"), QStringLiteral("0.8")},
                      QStringLiteral("VICTORY_SHARPEN"), {}},
                     {QStringLiteral("aniso"), QStringLiteral("Texture filtering"),
                      QStringLiteral("VICTORY_MAX_ANISO: the most anisotropic filtering the title's samplers get. 4 is its 4 GB default; 16 is sharper at an angle and a little slower."),
                      {QStringLiteral("Default (4x)"), QStringLiteral("8x"), QStringLiteral("16x")},
                      {QString(), QStringLiteral("8"), QStringLiteral("16")},
                      QStringLiteral("VICTORY_MAX_ANISO"), {}},
                     {QStringLiteral("ambient"), QStringLiteral("Dark areas"),
                      QStringLiteral("VICTORY_AMBIENT: the share of the indirect-light estimate that stands in for ray tracing. Higher lifts dark rooms, and nights with them."),
                      {QStringLiteral("Default (1.0)"), QStringLiteral("Darker (0.7)"), QStringLiteral("Brighter (1.3)")},
                      {QString(), QStringLiteral("0.7"), QStringLiteral("1.3")},
                      QStringLiteral("VICTORY_AMBIENT"), {}},
                     {QStringLiteral("mouseSens"), QStringLiteral("Mouse sensitivity"),
                      QStringLiteral("VICTORY_MOUSE_SENS: how far the camera turns for a mouse movement, with its keyboard and mouse controls."),
                      {QStringLiteral("Default (1.0)"), QStringLiteral("0.5"), QStringLiteral("1.5"), QStringLiteral("2.0")},
                      {QString(), QStringLiteral("0.5"), QStringLiteral("1.5"), QStringLiteral("2.0")},
                      QStringLiteral("VICTORY_MOUSE_SENS"), {}},
                     {QStringLiteral("invertY"), QStringLiteral("Invert mouse Y"),
                      QStringLiteral("VICTORY_MOUSE_INVERT_Y: moving the mouse forward looks down, with its keyboard and mouse controls."),
                      {QStringLiteral("Default (off)"), QStringLiteral("On")},
                      {QString(), QStringLiteral("1")},
                      QStringLiteral("VICTORY_MOUSE_INVERT_Y"), {}},
                     {QStringLiteral("windowMax"), QStringLiteral("Window size limit"),
                      QStringLiteral("VICTORY_WINDOW_MAX: the largest size the game's window opens at; the picture keeps the size the title renders at."),
                      {QStringLiteral("Default (fits the screen)"), QStringLiteral("1280x720"), QStringLiteral("1920x1080"), QStringLiteral("2560x1440")},
                      {QString(), QStringLiteral("1280x720"), QStringLiteral("1920x1080"), QStringLiteral("2560x1440")},
                      QStringLiteral("VICTORY_WINDOW_MAX"), {}}};
    // its launcher's performance HUD (Play-4GB-VRAM.cmd:168) and its "8gb" profile (lines 5-12), which
    // replaces five of the profile's values; an option's environment comes after the profile's
    lite.options = {{QStringLiteral("panel"), QStringLiteral("Performance HUD (F3)"),
                     QStringLiteral("Frame rate, frame times and memory over the picture (VICTORY_PANEL=1), on as its own launcher starts it; F3 hides and shows it in the game."),
                     true,
                     {{QStringLiteral("VICTORY_PANEL"), QStringLiteral("1")}}},
                    {QStringLiteral("ram8gb"), QStringLiteral("8 GB RAM profile"),
                     QStringLiteral("Its launcher's ultra-low memory profile for 8 GB PCs (Play-4GB-VRAM.cmd 8gb): fewer slots and smaller staging and card buffers. "
                                    "Also needs a 32 to 40 GB page file on an SSD."),
                     false,
                     {{QStringLiteral("VICTORY_DYNAMIC_SLOTS"), QStringLiteral("262144")}, {QStringLiteral("VICTORY_TEXTURE_STAGE_MB"), QStringLiteral("64")},
                      {QStringLiteral("VICTORY_CARD_BUFFERS_MB"), QStringLiteral("128")}, {QStringLiteral("VICTORY_WINDOW_IDLE_MS"), QStringLiteral("1500")},
                      {QStringLiteral("VICTORY_SEND_SPARE_MB"), QStringLiteral("16")}}}};
    lite.precache = {{{QStringLiteral("shaders"), QStringLiteral("--jobs"), QStringLiteral("{jobs}"), QStringLiteral("{gameDir}")}, QStringLiteral("victory-shaders"), false,
                      RunnerSpec::PrecacheCancel::Kill, QStringLiteral("Translating shaders")}};
    lite.precacheMethod = QStringLiteral("victory.exe shaders");
    lite.precacheNote = QStringLiteral("Translates every shader in the game; its first start otherwise does that while a black screen plays. Its own README recommends this once.");
    lite.cacheDir = victoryCache;
    // its base, cool_fox, ignores a close request: the window's own close command ends it
    lite.stop = RunnerSpec::Stop::SysCommandClose;
    lite.stopGraceMs = 5000;
    lite.embed = RunnerSpec::Embed::Docked;
    list << lite;

    // readmet3xt-lab/foxhound at v0.8.2: a fork of codec_d's cool_fox (whose GitHub repository is
    // gone) with DLSS Super Resolution and Frame Generation through NVIDIA's Streamline, a native
    // 1440p output and speed work of its own and of VIctory-NVIDIA, tested on one RTX 4070 SUPER
    // 12 GB and 32 GB PC. It publishes tested Windows builds, so this pins the release asset and its
    // SHA-256; the daily pin run moves it. On Windows 10 the fork needs Microsoft's Direct3D 12 runtime
    // in a D3D12 folder beside victory.exe: `victory get-d3d12` fetches and signature-checks it. Its environment is the switch set its own
    // launcher and play script test; the game's console reaches --console, and the 1440p output is
    // the per-game choice. The programs are unsigned, which the card says.
    // the decal heap's defragmentation and the heat-haze pass, left out
    const QString foxhoundLeaveOut = QStringLiteral("02384a60fda6f2d0,731a39171b568298");
    // its launcher's Base (launcher/Launcher.cs:510-534)
    const QList<QPair<QString, QString>> foxhoundProfile = {
        {QStringLiteral("VICTORY_THIN"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_JOIN_PARTS"), QStringLiteral("8")},
        {QStringLiteral("VICTORY_RELAY"), QStringLiteral("2")},
        {QStringLiteral("VICTORY_RELAY_COPY"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_WIDE_BACK"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_CARD_REHASH_RUNS"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_JOIN_COPIES"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_CARD_STEPS"), QStringLiteral("2")},
        {QStringLiteral("VICTORY_CARD_AWAKE"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_CARD_BUFFERS_MIN_KB"), QStringLiteral("64")},
        {QStringLiteral("VICTORY_INDIRECT_WINDOW"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_INDIRECT_BATCH"), QStringLiteral("2")},
        {QStringLiteral("VICTORY_UPLOAD_AHEAD"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_SHOW_AFTER"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_MAP_THREADS"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_WC_NO_BACK"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_WC_NO_BACK_MIN_KB"), QStringLiteral("1024")},
        {QStringLiteral("VICTORY_SOFT_VIEWS"), QStringLiteral("copies")},
        {QStringLiteral("VICTORY_TEXTURE_POOL"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_RIPE_BLOCKS"), QStringLiteral("0")},
        {QStringLiteral("VICTORY_TEXTURE_NO_WAIT"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_TEXTURE_CATCHUP"), QStringLiteral("0")},
        {QStringLiteral("VICTORY_TEXTURE_STAGE_MS"), QStringLiteral("16")},
        {QStringLiteral("VICTORY_LEVELS_ON_DEMAND"), QStringLiteral("0")},
        {QStringLiteral("VICTORY_PRELUDE_UPLOADS"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_SHOW_NEW_LATER"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_POOL_SMALL"), QStringLiteral("0")},
        {QStringLiteral("VICTORY_TABLED_REREAD"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_QUEUE_HOST_TEXTURES"), QStringLiteral("0")},
        {QStringLiteral("VICTORY_TEXSPK_PASS_MS"), QStringLiteral("8")},
        {QStringLiteral("VICTORY_PASSES_HOT"), QStringLiteral("1")},
        // submissions prepared while the one before is sent, the write watch asked beside the first steps,
        // card steps' slots on the sender (v0.8.2, Launcher.cs:520-522; host.rs:3422, watch.rs:736, host.rs:3349)
        {QStringLiteral("VICTORY_SUBMIT_SPLIT"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_ASK_FIRST"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_OFF_LINE"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_FAULT_UNLOCKED"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_STORE_BESIDE"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_GUARD_HOT"), QStringLiteral("50")},
        {QStringLiteral("VICTORY_HEAP_SYNC_FIRST"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_SYNC_IN_PLACE"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_SPANS_QUICK"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_SYNC_FINE"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_HEAP_SYNC_AT_SUBMIT"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_HELPER_PRIORITY"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_AMBIENT"), QStringLiteral("0.8")},
        {QStringLiteral("VICTORY_AMBIENT_AIR"), QStringLiteral("1.5")},
        {QStringLiteral("VICTORY_AMBIENT_SPECULAR"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_EARLY_DEPTH"), QStringLiteral("1")},
        {QStringLiteral("VICTORY_LEAVE_OUT"), foxhoundLeaveOut},
    };
    RunnerSpec fh;
    fh.id = QStringLiteral("foxhound");
    fh.name = QStringLiteral("Foxhound");
    fh.repo = QStringLiteral("readmet3xt-lab/foxhound");
    fh.badge = QStringLiteral("NVIDIA RTX \u00B7 DLSS");
    fh.recommendFor = RunnerSpec::Vendor::Nvidia;
    fh.recommendMinVramBytes = 8ULL * 1024 * 1024 * 1024;
    fh.recommendMinRamBytes = 30ULL * 1024 * 1024 * 1024;
    fh.recommendNeedsMeshShaders = true;
    fh.recommendWhy = QStringLiteral("Foxhound is tuned on an NVIDIA RTX 4070 SUPER with DLSS and needs an RTX 20xx or later for mesh shaders");
    fh.summary = QStringLiteral("VIctory fork (from cool_fox) tuned for NVIDIA RTX: DLSS, frame generation and a 1440p output.");
    fh.licence = QStringLiteral("GPL-3.0");
    fh.note = QStringLiteral("Plays your own dump of the Xbox Series package (1.0.2.1); it never bundles, downloads or points at game files, and nothing goes online. "
                             "Reports the game's licence as active; ray tracing is off (an estimate stands in). The programs are unsigned, so SmartScreen warns "
                             "once; official downloads are this repository's releases only. DLSS and Frame Generation need NVIDIA's Streamline SDK, which is not shipped: "
                             "unpack it so that runners\\foxhound\\streamline\\bin\\x64\\sl.interposer.dll exists. On Windows 10 run victory.exe get-d3d12 once first (the card says how). "
                             "The first start translates the game's shaders (minutes) unless "
                             "you warm up first. Needs an RTX 20xx or later (mesh shaders and shader model 6.6) and 32 GB of RAM; the 1440p output and DLSS need the unchanged "
                             "retail executable.");
    fh.windowsOnly = true;
    fh.install = RunnerSpec::Install::ReleaseAsset;
    fh.runtimeFile = QStringLiteral("D3D12/D3D12Core.dll");
    fh.runtimeHint = QStringLiteral("On Windows 10, run victory.exe get-d3d12 once from the install folder (it fetches Microsoft's runtime from nuget.org and keeps it only when Microsoft signed it), "
                                    "or copy the D3D12 folder from a PC that has one.");
    fh.releaseTag = QStringLiteral("v0.8.2");
    fh.assetName = QStringLiteral("foxhound-windows-x64.zip");
    fh.assetSha256 = QStringLiteral("cef02b7ced6347a59dde0e3088c14bb6e6255034d0451a3121804261908b72ee");
    fh.executable = QStringLiteral("victory.exe");
    fh.launchArgs = {QStringLiteral("run"), QStringLiteral("{gameExe}"), QStringLiteral("--execute"), QStringLiteral("--console"), QStringLiteral("{console}")};
    fh.environment = QList<QPair<QString, QString>>{{QStringLiteral("VICTORY_GAME_DIR"), QStringLiteral("{gameDir}")},
                                                    {QStringLiteral("VICTORY_CACHE_DIR"), QStringLiteral("{runnerDir}/cache")},
                                                    {QStringLiteral("VICTORY_DATA_DIR"), QStringLiteral("{runnerDir}/data")},
                                                    {QStringLiteral("VICTORY_STREAMLINE_DIR"), QStringLiteral("{runnerDir}/streamline/bin/x64")},
                                                    {QStringLiteral("VICTORY_DLSS_MODE"), QStringLiteral("quality")},
                                                    {QStringLiteral("VICTORY_LOG"), QStringLiteral("warn")},
                                                    {QStringLiteral("VICTORY_HOST_WAVE"), QStringLiteral("32")},
                                                    {QStringLiteral("VICTORY_PIPELINE_BOOK"), QStringLiteral("1")}} + foxhoundProfile;
    fh.clearEnvironment = {QStringLiteral("VICTORY_CONFIG"), QStringLiteral("VICTORY_KEYS"),
                           QStringLiteral("VICTORY_AMBIENT"), QStringLiteral("VICTORY_AMBIENT_AIR")};
    fh.options = {{QStringLiteral("dlss"), QStringLiteral("DLSS"),
                   QStringLiteral("DLSS Super Resolution in place of the title's upscaling, through NVIDIA's Streamline: needs the SDK folder the card describes, and an RTX card."),
                   true, {{QStringLiteral("VICTORY_DLSS"), QStringLiteral("1")}}}};
    fh.settings = {
        {QStringLiteral("native1440"), QStringLiteral("1440p output"),
         QStringLiteral("VICTORY_NATIVE_1440P: presents at 2560x1440 instead of the Series X's 4K, lighter on the card. Series X profile only; it stops a Series S run. Needs the unchanged retail executable."),
         {QStringLiteral("Default (the title's own output)"), QStringLiteral("2560x1440 (Series X)")},
         {QString(), QStringLiteral("1")},
         QStringLiteral("VICTORY_NATIVE_1440P"), {}},
        {QStringLiteral("dlssMode"), QStringLiteral("DLSS mode"),
         QStringLiteral("VICTORY_DLSS_MODE: the scene size DLSS renders at. Quality is the tested one; a smaller scene is faster and softer. Needs DLSS on."),
         {QStringLiteral("Default (Quality)"), QStringLiteral("DLAA (scene at full size)"), QStringLiteral("Balanced (scene at 58%)"), QStringLiteral("Performance (scene at 50%)"),
          QStringLiteral("Ultra Performance (scene at 33%)")},
         {QString(), QStringLiteral("dlaa"), QStringLiteral("balanced"), QStringLiteral("performance"), QStringLiteral("ultraperformance")},
         QStringLiteral("VICTORY_DLSS_MODE"), {}},
        {QStringLiteral("framegen"), QStringLiteral("Frame Generation"),
         QStringLiteral("VICTORY_FRAMEGEN: frames between the title's made by the card (RTX 40 or later, needs DLSS on and hardware GPU scheduling). Smoother, not more responsive."),
         {QStringLiteral("Default (off)"), QStringLiteral("On")},
         {QString(), QStringLiteral("1")},
         QStringLiteral("VICTORY_FRAMEGEN"), {}},
        {QStringLiteral("fps"), QStringLiteral("Frame rate"),
         QStringLiteral("VICTORY_FRAME_INTERVAL_MS: the interval frames begin at, whatever the title asks (its own is 30). 30 is the stable choice."),
         {QStringLiteral("Default (the title's 30)"), QStringLiteral("40"), QStringLiteral("60")},
         {QString(), QStringLiteral("25"), QStringLiteral("16.667")},
         QStringLiteral("VICTORY_FRAME_INTERVAL_MS"), {}},
        {QStringLiteral("vram"), QStringLiteral("VRAM limit"),
         QStringLiteral("VICTORY_VRAM_BUDGET_MB: the most video memory the layer plans with; Auto is what Windows reports for the card."),
         {QStringLiteral("Auto"), QStringLiteral("6 GB"), QStringLiteral("8 GB"), QStringLiteral("10 GB"), QStringLiteral("12 GB"), QStringLiteral("16 GB"), QStringLiteral("20 GB"), QStringLiteral("24 GB")},
         {QString(), QStringLiteral("6144"), QStringLiteral("8192"), QStringLiteral("10240"), QStringLiteral("12288"), QStringLiteral("16384"), QStringLiteral("20480"), QStringLiteral("24576")},
         QStringLiteral("VICTORY_VRAM_BUDGET_MB"), {}},
        {QStringLiteral("textures"), QStringLiteral("Texture loading"),
         QStringLiteral("VICTORY_LEVELS_ON_DEMAND: detail levels fetched as they are shown, for a card short of memory; the default loads every level (sharp)."),
         {QStringLiteral("Default (all detail)"), QStringLiteral("On demand (less VRAM)")},
         {QString(), QStringLiteral("1")},
         QStringLiteral("VICTORY_LEVELS_ON_DEMAND"), {}},
        // the rest of its launcher's Settings.Options (Launcher.cs:449-505) and what they set
        // (Environment_, Launcher.cs:574-650). Its own Display default is fullscreen; here the window is
        // docked, so the default leaves the title's window as it made it (lifecycle.rs:262-284).
        {QStringLiteral("display"), QStringLiteral("Display"),
         QStringLiteral("VICTORY_DISPLAY: how the game's window is shown. Full screen fills the monitor without a frame; borderless keeps the picture's size. Exclusive full screen is not available."),
         {QStringLiteral("Default (the title's window)"), QStringLiteral("Full screen (borderless)"), QStringLiteral("Borderless window")},
         {QString(), QStringLiteral("fullscreen"), QStringLiteral("borderless")},
         QStringLiteral("VICTORY_DISPLAY"), {}},
        {QStringLiteral("ambient"), QStringLiteral("Dark areas"),
         QStringLiteral("VICTORY_AMBIENT: ray tracing is off, so an estimate stands in for indirect light. A higher share lifts dark rooms and shadows."),
         {QStringLiteral("Default (0.8, as tested)"), QStringLiteral("Darker (0.6)"), QStringLiteral("Brighter (1.0)"), QStringLiteral("Bright (1.3)"), QStringLiteral("Brightest (1.6)")},
         {QString(), QStringLiteral("0.6"), QStringLiteral("1.0"), QStringLiteral("1.3"), QStringLiteral("1.6")},
         QStringLiteral("VICTORY_AMBIENT"), {}},
        // a choice replaces the variable, so it repeats the profile's two programs (Launcher.cs:603 appends)
        {QStringLiteral("water"), QStringLiteral("Water"),
         QStringLiteral("VICTORY_LEAVE_OUT: leaves out the two water-light programs that show black patches on NVIDIA. No patches, darker and bluer water, about 15 ms less a frame in water scenes."),
         {QStringLiteral("Default (with its light)"), QStringLiteral("No dark patches")},
         {QString(), foxhoundLeaveOut + QStringLiteral(",5dc3b25986622949,6f225b641c5b0708")},
         QStringLiteral("VICTORY_LEAVE_OUT"), {}},
        {QStringLiteral("multiFrameGen"), QStringLiteral("Multi Frame Generation"),
         QStringLiteral("VICTORY_FRAMEGEN_FRAMES: frames shown for each one the title makes, with Frame Generation on. RTX 50 only, and untested by its author."),
         {QStringLiteral("Default (2x)"), QStringLiteral("3x"), QStringLiteral("4x")},
         {QString(), QStringLiteral("3"), QStringLiteral("4")},
         QStringLiteral("VICTORY_FRAMEGEN_FRAMES"), {}},
        {QStringLiteral("scene1080"), QStringLiteral("1080p scene"),
         QStringLiteral("VICTORY_RENDER_1080P: draws the scene at 1080p and presents it at 2560x1440. Series X profile only; it stops a Series S run. DLSS sets the scene's size while it is on."),
         {QStringLiteral("Default (off)"), QStringLiteral("1080p scene, 1440p output")},
         {QString(), QStringLiteral("1")},
         QStringLiteral("VICTORY_RENDER_1080P"), {}},
        {QStringLiteral("adapter"), QStringLiteral("Graphics card"),
         QStringLiteral("VICTORY_ADAPTER: on a PC with two graphics cards, the one to run on, by part of its name. Default is the card with the most memory of its own, which a name that matches no card also gets."),
         {QStringLiteral("Default (most VRAM)"), QStringLiteral("NVIDIA"), QStringLiteral("AMD"), QStringLiteral("Intel")},
         {QString(), QStringLiteral("NVIDIA"), QStringLiteral("AMD"), QStringLiteral("Intel")},
         QStringLiteral("VICTORY_ADAPTER"), {}},
        {QStringLiteral("tearing"), QStringLiteral("Tearing"),
         QStringLiteral("VICTORY_TEARING: off waits for the screen's refresh before a frame is shown, with no tearing and a little more delay."),
         {QStringLiteral("Default (allowed)"), QStringLiteral("Off (wait for refresh)")},
         {QString(), QStringLiteral("0")},
         QStringLiteral("VICTORY_TEARING"), {}}};
    fh.precache = {{{QStringLiteral("shaders"), QStringLiteral("--jobs"), QStringLiteral("{jobs}"), QStringLiteral("{gameDir}")}, QStringLiteral("coolfox-shaders"), false,
                    RunnerSpec::PrecacheCancel::Kill, QStringLiteral("Translating shaders")},
                   {{QStringLiteral("warm"), QStringLiteral("--used"), QStringLiteral("--jobs"), QStringLiteral("{jobs}")}, QStringLiteral("victory-warm"), false,
                    RunnerSpec::PrecacheCancel::Kill, QStringLiteral("Building pipelines"),
                    {QStringLiteral("{cacheDir}/pipelines/known-pipelines.bin")},
                    QStringLiteral("Play once with Foxhound to record pipelines; the next warm-up builds them.")}};
    fh.precacheMethod = QStringLiteral("Shaders + warm --used");
    fh.precacheNote = QStringLiteral("Translates every shader in the game, then builds the pipelines earlier runs drew with, so the title starts seconds after instead of minutes.");
    fh.cacheDir = QStringLiteral("{runnerDir}/cache");
    // its base, cool_fox, ignores a close request: the window's own close command ends it
    fh.stop = RunnerSpec::Stop::SysCommandClose;
    fh.stopGraceMs = 5000;
    fh.embed = RunnerSpec::Embed::Docked;
    list << fh;

    // The Whiplash team's two VIctory forks (GPL-3.0-or-later): Whiplash-AMD (victory.exe) and
    // Whiplash-NVIDIA (whiplash-nvidia.exe, by way of VIctory-NVIDIA), audited 2026-11-30 (CAPA-110).
    // They have no Git home: the team hands out one zip, so each tree is mirrored as a source
    // archive on files.zortos.me (scripts/whiplash_mirror.py), pinned by its SHA-256 and built here
    // with cargo in the archive's root, never from a prebuilt program. Their PowerShell launcher is
    // not used: its firewall rules duplicate what the runtime's HLE already does (off-machine
    // connections, DNS and proxies refused in victory-hle's net.rs), and what it sets for a run is
    // set below. scripts/pin_runners.py moves both pins along the mirror's index.json.
    const QList<QStringList> whiplashBuild = {{QStringLiteral("cargo"), QStringLiteral("build"), QStringLiteral("--locked"), QStringLiteral("--release"), QStringLiteral("-p"),
                                               QStringLiteral("victory"), QStringLiteral("--bins"), QStringLiteral("--target"), QStringLiteral("x86_64-pc-windows-msvc")}};
    // its launcher's Preload shaders, as it runs them: shaders over the game, then warm --used
    const auto whiplashPrecache = [](const QString& name) {
        return QList<RunnerSpec::PrecacheStep>{
            {{QStringLiteral("shaders"), QStringLiteral("{gameDir}")}, QStringLiteral("victory-shaders"), false, RunnerSpec::PrecacheCancel::Kill, QStringLiteral("Translating shaders")},
            {{QStringLiteral("warm"), QStringLiteral("--used")}, QStringLiteral("victory-warm"), false, RunnerSpec::PrecacheCancel::Kill, QStringLiteral("Building pipelines"),
             {QStringLiteral("{cacheDir}/pipelines/known-pipelines.bin")}, QStringLiteral("Play once with %1 with pipelines recorded, then warm up.").arg(name)}};
    };

    RunnerSpec wa;
    wa.id = QStringLiteral("whiplash-amd");
    wa.name = QStringLiteral("Whiplash (AMD)");
    wa.author = QStringLiteral("the Whiplash team");
    wa.badge = QStringLiteral("AMD Radeon");
    wa.recommendFor = RunnerSpec::Vendor::Amd;
    wa.recommendWhy = QStringLiteral("Whiplash (AMD) is the Whiplash team's fork for Radeon GPUs");
    wa.summary = QStringLiteral("The Whiplash team's VIctory fork for Radeon GPUs, built from its mirrored source.");
    wa.licence = QStringLiteral("GPL-3.0-or-later");
    wa.note = QStringLiteral("Built on this PC from the team's own source, mirrored on files.zortos.me and checked against its SHA-256 before anything is built; "
                             "no prebuilt program is ever downloaded. It reports the game's licence as active and keeps the game offline by itself. "
                             "Its own launcher's firewall rules are not added: they need administrator approval, and the runtime already refuses every off-machine connection.");
    wa.windowsOnly = true;
    wa.runtimeFile = QStringLiteral("D3D12/D3D12Core.dll");
    wa.runtimeFetchFromNuget = true;
    wa.runtimeHint = QStringLiteral("The launcher fetches Microsoft's D3D12 Agility SDK into the D3D12 folder named above on Windows 10. "
                                    "If that fails, put Microsoft's D3D12Core.dll there by hand.");
    wa.install = RunnerSpec::Install::BuildFromSource;
    wa.releaseTag = QStringLiteral("2026.11.30");
    wa.assetName = QStringLiteral("whiplash-amd-source.zip");
    wa.assetSha256 = QStringLiteral("fd915f09763d0aae072e6ca3af4490d22b74abf20e59ddecf21eac5c24588b15");
    wa.assetUrl = QStringLiteral("https://files.zortos.me/whiplash/{tag}/whiplash-amd-source.zip");
    wa.toolchains = {QStringLiteral("msvc"), QStringLiteral("rust")};
    wa.buildSteps = whiplashBuild;
    wa.artifacts = {{QStringLiteral("x86_64-pc-windows-msvc/release/victory.exe"), QStringLiteral("victory.exe")}};
    wa.executable = QStringLiteral("victory.exe");
    wa.buildNote = QStringLiteral("Whiplash (AMD) is built from source on this PC. It needs Rust and the Visual Studio C++ build tools (installed if missing), "
                                  "and cargo fetches its crates during the build; build times have not been measured yet.");
    wa.launchArgs = {QStringLiteral("run"), QStringLiteral("{gameExe}"), QStringLiteral("--console"), QStringLiteral("{console}"), QStringLiteral("--execute")};
    // its launcher's Team default preset (lib/Core.ps1, Get-TeamSwitches), less the ambient light,
    // which is a switch here, and the log at warn, as its launcher keeps it while run logs are off
    wa.environment = {{QStringLiteral("VICTORY_GAME_DIR"), QStringLiteral("{gameExeDir}")},
                      {QStringLiteral("VICTORY_CACHE_DIR"), QStringLiteral("{runnerDir}/cache")},
                      {QStringLiteral("VICTORY_DATA_DIR"), QStringLiteral("{runnerDir}/data")},
                      {QStringLiteral("VICTORY_LOG"), QStringLiteral("warn")}};
    for (const auto& [name, value] : QList<QPair<const char*, const char*>>{
             {"TEXTURE_NO_WAIT", "1"}, {"RELAY", "2"}, {"WIDE_BACK", "1"}, {"CARD_REHASH_RUNS", "1"}, {"JOIN_COPIES", "1"}, {"INDIRECT_WINDOW", "1"},
             {"RELAY_COPY", "1"}, {"CARD_STEPS", "2"}, {"INDIRECT_BATCH", "2"}, {"MAP_THREADS", "1"}, {"TITLE_PRIORITIES", "0"}, {"CARD_AWAKE", "1"},
             {"SHOW_AFTER", "1"}, {"THIN", "1"}, {"JOIN_PARTS", "8"}, {"UPLOAD_AHEAD", "1"}})
        wa.environment << qMakePair(QStringLiteral("VICTORY_") + QLatin1String(name), QString::fromLatin1(value));
    // its launcher starts the runtime with no VICTORY_* variable but its own: none that a switch here
    // leaves unset may come from the launcher's environment
    wa.clearEnvironment = {QStringLiteral("VICTORY_CONFIG"), QStringLiteral("VICTORY_KEYS"), QStringLiteral("VICTORY_BVH_BUILDER"), QStringLiteral("VICTORY_AMBIENT"),
                           QStringLiteral("VICTORY_PIPELINE_BOOK"), QStringLiteral("VICTORY_UNDER_WIDE"), QStringLiteral("VICTORY_LAND_ECHO"),
                           QStringLiteral("VICTORY_OUTPUT"), QStringLiteral("VICTORY_RENDER_SCALE"),
                           // its launcher hands the game only its own set; VICTORY_FSR_4K would even abort runs
                           QStringLiteral("VICTORY_FSR_4K"), QStringLiteral("VICTORY_FIDELITYFX_DIR"), QStringLiteral("VICTORY_FFX_SCALE"),
                           QStringLiteral("VICTORY_DISPLAY_MODE"), QStringLiteral("VICTORY_LEVELS_ON_DEMAND")};
    wa.options = {{QStringLiteral("rayTracing"), QStringLiteral("Ray tracing"),
                   QStringLiteral("Builds the game's ray-tracing structures on the GPU (VICTORY_BVH_BUILDER=1). On in Whiplash's Team default; off is faster."), true,
                   {{QStringLiteral("VICTORY_BVH_BUILDER"), QStringLiteral("1")}}},
                  {QStringLiteral("ambient"), QStringLiteral("Ambient light estimate"),
                   QStringLiteral("The team's stand-in for light the title traces rays for (VICTORY_AMBIENT=0.8). Off, rooms with no lamp go dark."), true,
                   {{QStringLiteral("VICTORY_AMBIENT"), QStringLiteral("0.8")}}},
                  {QStringLiteral("safeMode"), QStringLiteral("Team safe mode"),
                   QStringLiteral("Whiplash's safe preset: without the newer, faster submission paths (thin lists, joined parts, uploads ahead). Try it if a scene breaks."), false,
                   {{QStringLiteral("VICTORY_UNDER_WIDE"), QStringLiteral("0")}, {QStringLiteral("VICTORY_LAND_ECHO"), QStringLiteral("0")},
                    {QStringLiteral("VICTORY_THIN"), QStringLiteral("0")}, {QStringLiteral("VICTORY_JOIN_PARTS"), QStringLiteral("1")},
                    {QStringLiteral("VICTORY_UPLOAD_AHEAD"), QStringLiteral("0")}}},
                  {QStringLiteral("recordPipelines"), QStringLiteral("Record pipelines"),
                   QStringLiteral("Writes down every pipeline the game makes (VICTORY_PIPELINE_BOOK=1), so a warm-up can build them before the next start."), false,
                   {{QStringLiteral("VICTORY_PIPELINE_BOOK"), QStringLiteral("1")}}}};
    // its launcher's Resolution list is these two variables together (lib/Core.ps1, Get-WhiplashResolutions)
    wa.settings = {{QStringLiteral("output"), QStringLiteral("Output size"),
                    QStringLiteral("VICTORY_OUTPUT: the picture the title renders to. Unset it is the Series X's 4K, drawn at two thirds of it."),
                    {QStringLiteral("Default (4K)"), QStringLiteral("720p"), QStringLiteral("1080p"), QStringLiteral("1440p")},
                    {QString(), QStringLiteral("1280x720"), QStringLiteral("1920x1080"), QStringLiteral("2560x1440")},
                    QStringLiteral("VICTORY_OUTPUT"), {}},
                   {QStringLiteral("renderScale"), QStringLiteral("Render scale"),
                    QStringLiteral("VICTORY_RENDER_SCALE: how much of the output the world is drawn at. Native draws every pixel: sharper and slower."),
                    {QStringLiteral("Default (two thirds)"), QStringLiteral("Native")},
                    {QString(), QStringLiteral("1.0")},
                    QStringLiteral("VICTORY_RENDER_SCALE"), {}},
                   {QStringLiteral("log"), QStringLiteral("Log detail"),
                    QStringLiteral("VICTORY_LOG: warnings only, or info, which adds the frame rate and loading lines to the run log."),
                    {QStringLiteral("Default (warnings)"), QStringLiteral("Info")},
                    {QString(), QStringLiteral("info")},
                    QStringLiteral("VICTORY_LOG"), {}}};
    wa.precache = whiplashPrecache(wa.name);
    wa.precacheMethod = QStringLiteral("Shaders + warm --used");
    wa.precacheNote = QStringLiteral("Translates every shader in the game, then builds the pipelines earlier runs recorded (turn on Record pipelines and play once first).");
    wa.cacheDir = QStringLiteral("{runnerDir}/cache");
    wa.stop = RunnerSpec::Stop::SysCommandClose;
    wa.stopGraceMs = 5000;
    wa.embed = RunnerSpec::Embed::Docked;
    list << wa;

    // whiplash-nvidia.exe play is VIctory-NVIDIA's: it clears every VICTORY_* variable but its paths
    // and log (play.rs, KEPT) and starts from its own switch set, and its F1 menu saves choices to
    // victory-settings.txt in VICTORY_HOME. Its DLSS, frame generation, console and resolution are
    // read from that file over its flags, so they stay in the F1 menu (only --series-s, for a game
    // set to Series S, is passed until the menu saves a console). Every other switch it offers is
    // set with --set, which wins over the file: the toggles and choices below are its F1 menu's
    // Graphics, Lighting, Overlay and Input rows (host/menu.rs), with its defaults; its Advanced rows
    // are left to the F1 menu.
    const auto set = [](const char* name, const char* value) {
        return QStringList{QStringLiteral("--set"), QStringLiteral("VICTORY_%1=%2").arg(QLatin1String(name), QLatin1String(value))};
    };
    RunnerSpec wn;
    wn.id = QStringLiteral("whiplash-nvidia");
    wn.name = QStringLiteral("Whiplash (NVIDIA)");
    wn.author = QStringLiteral("the Whiplash team");
    wn.badge = QStringLiteral("NVIDIA GeForce");
    wn.recommendFor = RunnerSpec::Vendor::Nvidia;
    wn.recommendWhy = QStringLiteral("Whiplash (NVIDIA) is the Whiplash team's fork for GeForce GPUs");
    wn.summary = QStringLiteral("The Whiplash team's VIctory-NVIDIA fork for GeForce GPUs, with an F1 settings menu, built from its mirrored source.");
    wn.licence = QStringLiteral("GPL-3.0-or-later");
    wn.note = QStringLiteral("Built on this PC from the team's own source, mirrored on files.zortos.me and checked against its SHA-256 before anything is built; "
                             "no prebuilt program is ever downloaded. DLSS, frame generation, console and the Series S resolution are chosen in its F1 menu in the game (Series X always renders at 3840x2160 in this build); "
                             "DLSS needs NVIDIA's Streamline files in the nvidia-sdk folder of this runner's folder, which it never downloads. "
                             "It reports the game's licence as active and keeps the game offline by itself, so its own launcher's firewall rules are not added.");
    wn.windowsOnly = true;
    wn.runtimeFile = QStringLiteral("D3D12/D3D12Core.dll");
    wn.runtimeFetchFromNuget = true;
    wn.runtimeHint = QStringLiteral("The launcher fetches Microsoft's D3D12 Agility SDK into the D3D12 folder named above on Windows 10. "
                                    "If that fails, put Microsoft's D3D12Core.dll there by hand.");
    wn.install = RunnerSpec::Install::BuildFromSource;
    wn.releaseTag = QStringLiteral("2026.11.30");
    wn.assetName = QStringLiteral("whiplash-nvidia-source.zip");
    wn.assetSha256 = QStringLiteral("7e73b51eee094225e1a9fd2a3acf89557b5bbc3dba7c24e4abd5b880662f36bf");
    wn.assetUrl = QStringLiteral("https://files.zortos.me/whiplash/{tag}/whiplash-nvidia-source.zip");
    wn.toolchains = {QStringLiteral("msvc"), QStringLiteral("rust")};
    wn.buildSteps = whiplashBuild;
    wn.artifacts = {{QStringLiteral("x86_64-pc-windows-msvc/release/whiplash-nvidia.exe"), QStringLiteral("whiplash-nvidia.exe")}};
    wn.executable = QStringLiteral("whiplash-nvidia.exe");
    wn.buildNote = QStringLiteral("Whiplash (NVIDIA) is built from source on this PC. It needs Rust and the Visual Studio C++ build tools (installed if missing), "
                                  "and cargo fetches its crates during the build; build times have not been measured yet.");
    wn.launchArgs = {QStringLiteral("play"), QStringLiteral("{gameExe}"), QStringLiteral("{seriesS}")};
    // VICTORY_HOME puts its F1 menu's file, its logs and the nvidia-sdk folder in the runner's own folder
    wn.environment = {{QStringLiteral("VICTORY_HOME"), QStringLiteral("{runnerDir}")},
                      {QStringLiteral("VICTORY_GAME_DIR"), QStringLiteral("{gameExeDir}")},
                      {QStringLiteral("VICTORY_CACHE_DIR"), QStringLiteral("{runnerDir}/cache")},
                      {QStringLiteral("VICTORY_DATA_DIR"), QStringLiteral("{runnerDir}/data")},
                      {QStringLiteral("VICTORY_LOG"), QStringLiteral("warn")}};
    // a non-empty WHIPLASH_X is copied over VICTORY_X at its start (main.rs), so a global one would win over these paths
    wn.clearEnvironment = {QStringLiteral("VICTORY_CONFIG"), QStringLiteral("VICTORY_KEYS"), QStringLiteral("VICTORY_PRELOAD"), QStringLiteral("WHIPLASH_PRELOAD"),
                           QStringLiteral("WHIPLASH_HOME"), QStringLiteral("WHIPLASH_CONFIG"), QStringLiteral("WHIPLASH_GAME_DIR"), QStringLiteral("WHIPLASH_CACHE_DIR"),
                           QStringLiteral("WHIPLASH_DATA_DIR"), QStringLiteral("WHIPLASH_LOG"), QStringLiteral("WHIPLASH_STREAMLINE_DIR"), QStringLiteral("WHIPLASH_FIDELITYFX_DIR")};
    // only the side away from Whiplash's default passes a --set: the F1 menu saves only rows changed in a
    // run, so a --set passed at every start would undo such a change at the next one
    const auto toggle = [&set](const char* key, const char* label, const char* description, bool on, const char* name, const char* onValue, const char* offValue) {
        return RunnerSpec::Option{QLatin1String(key), QLatin1String(label), QLatin1String(description) + QStringLiteral(" At Whiplash's default, its F1 menu's choice applies."), on, {},
                                  on ? QStringList{} : set(name, onValue), on ? set(name, offValue) : QStringList{}};
    };
    wn.options = {toggle("fullscreen", "Borderless fullscreen", "A borderless window that covers the display (VICTORY_FULLSCREEN). Off in Whiplash.", false, "FULLSCREEN", "1", ""),
                  toggle("bvh", "Full ray-tracing BVH", "Builds the game's whole ray-tracing structure (VICTORY_BVH_BUILDER). Experimental: a few frames a second for now.", false,
                         "BVH_BUILDER", "1", ""),
                  toggle("reflections", "Reflection fallback", "Approximate specular reflections where the title would trace rays (VICTORY_AMBIENT_SPECULAR).", true,
                         "AMBIENT_SPECULAR", "1", ""),
                  toggle("water", "Water lighting", "The water's own tiled lighting passes (VICTORY_WATER_LIGHT). Off leaves them out.", true, "WATER_LIGHT", "", "0"),
                  toggle("skipHaze", "Skip heat haze and decal defrag", "Leaves out two effects that are expensive for now (VICTORY_LEAVE_OUT). On in Whiplash: faster.", true,
                         "LEAVE_OUT", "02384a60fda6f2d0,731a39171b568298", ""),
                  toggle("fpsCounter", "FPS counter", "The frame rate in the top-left corner (VICTORY_FPS_LINE).", true, "FPS_LINE", "1", "0"),
                  toggle("mouseCapture", "Lock cursor to window", "Confines the mouse cursor to the game window (VICTORY_MOUSE_CAPTURE).", false, "MOUSE_CAPTURE", "1", ""),
                  toggle("englishKeys", "Force English keyboard layout", "Types with the English layout whatever the Windows input language is (VICTORY_IME_ENGLISH).", false,
                         "IME_ENGLISH", "1", "")};
    wn.settings = {{QStringLiteral("fps"), QStringLiteral("Frame rate cap"),
                    QStringLiteral("VICTORY_FRAME_INTERVAL_US: the rate frames begin at, over the F1 menu's FPS limit. 30 is the console's own."),
                    {QStringLiteral("Default (the F1 menu's)"), QStringLiteral("30"), QStringLiteral("60"), QStringLiteral("120")},
                    {QString(), QStringLiteral("33333"), QStringLiteral("16667"), QStringLiteral("8333")},
                    {}, {QStringLiteral("--set"), QStringLiteral("VICTORY_FRAME_INTERVAL_US={value}")}},
                   {QStringLiteral("ambient"), QStringLiteral("Ambient light fallback"),
                    QStringLiteral("VICTORY_AMBIENT: an approximate ambient light where the title would trace rays; the number is its strength. Default is 0.8."),
                    {QStringLiteral("Default (0.8)"), QStringLiteral("Brighter (1.0)"), QStringLiteral("Dimmer (0.5)"), QStringLiteral("Off")},
                    {QString(), QStringLiteral("1"), QStringLiteral("0.5"), QStringLiteral("0")},
                    {}, {QStringLiteral("--set"), QStringLiteral("VICTORY_AMBIENT={value}")}},
                   {QStringLiteral("fog"), QStringLiteral("Fog brightness clamp"),
                    QStringLiteral("VICTORY_AMBIENT_AIR: how bright volumetric fog may get with the ambient fallback. Default is 1.5."),
                    {QStringLiteral("Default (1.5)"), QStringLiteral("1"), QStringLiteral("2")},
                    {QString(), QStringLiteral("1"), QStringLiteral("2")},
                    {}, {QStringLiteral("--set"), QStringLiteral("VICTORY_AMBIENT_AIR={value}")}},
                   {QStringLiteral("dlssPreset"), QStringLiteral("DLSS model preset"),
                    QStringLiteral("VICTORY_DLSS_PRESET: which DLSS model runs while DLSS is on in the F1 menu. Default lets the installed DLSS choose."),
                    {QStringLiteral("Default (DLSS's)"), QStringLiteral("K"), QStringLiteral("J"), QStringLiteral("M"), QStringLiteral("L")},
                    {QString(), QStringLiteral("k"), QStringLiteral("j"), QStringLiteral("m"), QStringLiteral("l")},
                    {}, {QStringLiteral("--set"), QStringLiteral("VICTORY_DLSS_PRESET={value}")}}};
    wn.precache = whiplashPrecache(wn.name);
    wn.precacheMethod = QStringLiteral("Shaders + warm --used");
    wn.precacheNote = QStringLiteral("Translates every shader in the game, then builds the pipelines earlier runs recorded (it records them while playing).");
    wn.cacheDir = QStringLiteral("{runnerDir}/cache");
    wn.stop = RunnerSpec::Stop::CloseWindow;
    wn.stopGraceMs = 10000;
    wn.embed = RunnerSpec::Embed::Docked;
    list << wn;

    return list;
}

}

// %XSEMU_RUNNER_FEED% names a JSON file that re-pins runners, for tests and the screenshot lever:
// {"kelvaroq": {"tag": "...", "asset": "...", "sha256": "...", "url": "file:///...", "executable": "...",
//   "launchArgs": [...], "precache": [{"args": [...], "parser": "...", "check": true, "closeStdin": true}],
//   "cacheDir": "..."}, "victory-dexnom": {"commit": "...", "repo": "file:///...", "buildSteps": [[...]],
//   "artifacts": {"built": "in-bin"}}}
// A "repo" is on GitHub unless the entry names its "forge" too.
// {"keep": true} keeps the curated pin and only lifts the Windows-only limit.
static void applyFeed(QList<RunnerSpec>& list)
{
    const QString path = qEnvironmentVariable("XSEMU_RUNNER_FEED");
    if (path.isEmpty())
        return;
    QFile f(path);
    if (!f.open(QIODevice::ReadOnly))
        return;
    const QJsonObject feed = QJsonDocument::fromJson(f.readAll()).object();
    auto strings = [](const QJsonValue& v) {
        QStringList out;
        for (const QJsonValue& s : v.toArray())
            out << s.toString();
        return out;
    };
    for (RunnerSpec& r : list) {
        const QJsonObject o = feed.value(r.id).toObject();
        if (o.isEmpty() || r.shipsWithLauncher())
            continue;
        r.windowsOnly = false;
        // The pre-cache is a capability, not part of the pin: a feed may correct it on a platform
        // where it differs ("precache": [] says the runner has none) even while it keeps the pin.
        if (o.contains(QLatin1String("precache"))) {
            r.precache.clear();
            for (const QJsonValue& step : o.value(QLatin1String("precache")).toArray()) {
                const QJsonObject st = step.toObject();
                r.precache << RunnerSpec::PrecacheStep{strings(st.value(QLatin1String("args"))), st.value(QLatin1String("parser")).toString(r.id),
                                                       st.value(QLatin1String("check")).toBool(),
                                                       st.value(QLatin1String("closeStdin")).toBool() ? RunnerSpec::PrecacheCancel::CloseStdin : RunnerSpec::PrecacheCancel::Kill};
            }
        }
        if (o.value(QLatin1String("keep")).toBool())
            continue; // the curated pin as it is, on any OS: a stand-in program plays the runner
        if (o.contains(QLatin1String("commit"))) {
            r.install = RunnerSpec::Install::BuildFromSource;
            r.commit = o.value(QLatin1String("commit")).toString();
            if (o.contains(QLatin1String("repo"))) {
                r.repo = o.value(QLatin1String("repo")).toString();
                r.forge = o.value(QLatin1String("forge")).toString();
            }
            r.tree = o.value(QLatin1String("tree")).toString();
            r.remotes = strings(o.value(QLatin1String("remotes")));
        } else {
            r.install = RunnerSpec::Install::ReleaseAsset;
            r.releaseTag = o.value(QLatin1String("tag")).toString();
            r.assetName = o.value(QLatin1String("asset")).toString();
            r.assetSha256 = o.value(QLatin1String("sha256")).toString().toLower();
            r.assetUrl = o.value(QLatin1String("url")).toString();
        }
        r.executable = o.value(QLatin1String("executable")).toString(r.executable);
        if (o.contains(QLatin1String("launchArgs")))
            r.launchArgs = strings(o.value(QLatin1String("launchArgs")));
        r.cacheDir = o.value(QLatin1String("cacheDir")).toString(r.cacheDir);
        r.fileSha256.clear();
        r.copyFiles.clear();
        r.fetches.clear();
        r.toolchains.clear();
        r.environment.clear();
        r.options.clear();
        r.settings.clear();
        r.configFile.clear();
        r.configPaths.clear();
        if (o.contains(QLatin1String("buildSteps"))) {
            r.buildSteps.clear();
            for (const QJsonValue& step : o.value(QLatin1String("buildSteps")).toArray())
                r.buildSteps << strings(step);
        }
        if (o.contains(QLatin1String("artifacts"))) {
            r.artifacts.clear();
            const QJsonObject art = o.value(QLatin1String("artifacts")).toObject();
            for (auto it = art.begin(); it != art.end(); ++it)
                r.artifacts << qMakePair(it.key(), it.value().toString());
        }
    }
}

const QList<RunnerSpec>& curated()
{
    static const QList<RunnerSpec> list = [] {
        QList<RunnerSpec> l = build();
        applyFeed(l);
        return l;
    }();
    return list;
}

const RunnerSpec* find(const QString& id)
{
    for (const RunnerSpec& r : curated()) {
        if (r.id == id)
            return &r;
    }
    return nullptr;
}

int windowsBuild()
{
    // tests and the screenshot lever stand in for the OS, as %XSEMU_GPU% stands in for the GPU (read
    // every time, so a test may change it; the real probe is read once)
    const QByteArray forced = qgetenv("XSEMU_WINDOWS_BUILD");
    if (!forced.isEmpty())
        return forced.toInt();
    static const int build = [] {
#ifdef Q_OS_WIN
        // GetVersionEx reports Windows 8.1 without a manifest; RtlGetVersion reports the real build
        using RtlGetVersionFn = LONG(WINAPI*)(PRTL_OSVERSIONINFOW);
        if (const HMODULE ntdll = GetModuleHandleW(L"ntdll.dll")) {
            if (const auto rtlGetVersion = reinterpret_cast<RtlGetVersionFn>(reinterpret_cast<void*>(GetProcAddress(ntdll, "RtlGetVersion")))) {
                RTL_OSVERSIONINFOW info{};
                info.dwOSVersionInfoSize = sizeof(info);
                if (rtlGetVersion(&info) == 0)
                    return int(info.dwBuildNumber);
            }
        }
        return 0;
#else
        return 0;
#endif
    }();
    return build;
}

bool onWindows10()
{
    const int build = windowsBuild();
    return build > 0 && build < 22000;
}

bool gpuRunsMeshShaders(quint32 vendorId, const QString& gpuName)
{
    if (gpuName.isEmpty())
        return false;
    switch (vendorId) {
    case kVendorNvidia:
        // Turing and later: RTX 20xx and up (workstation RTX names too), and the GTX 16xx line.
        // GTX 10xx and older, TITAN and Quadro P are Pascal or earlier, with no mesh shaders.
        return gpuName.contains(QLatin1String("RTX"), Qt::CaseInsensitive) || gpuName.contains(QLatin1String("GTX 16"), Qt::CaseInsensitive);
    case kVendorAmd:
        // RDNA 2 and later: RX 6000/7000/9000. RX 5000 and older, RX Vega and Radeon VII are not.
        if (!gpuName.contains(QLatin1String("RX "), Qt::CaseInsensitive))
            return false;
        for (const QString& word : gpuName.split(QLatin1Char(' '), Qt::SkipEmptyParts)) {
            bool digits = false;
            const uint model = word.toUInt(&digits);
            if (digits)
                return model >= 6000;
        }
        return false;
    case kVendorIntel: return gpuName.contains(QLatin1String("Arc"), Qt::CaseInsensitive);
    default: return false;
    }
}

QString gpuUploadHeapsProblem(int windowsBuild, quint32 vendorId, const QString& gpuName, GpuUploadHeaps reported)
{
    const QString gpu = gpuName.isEmpty() ? QStringLiteral("this PC's GPU") : gpuName;
    if (reported == GpuUploadHeaps::Supported)
        return {};
    if (reported == GpuUploadHeaps::Unsupported)
        return QStringLiteral("Direct3D 12 on this PC offers no GPU upload heaps for %1 (resizable BAR is off, or not all of the card's memory is visible through it).").arg(gpu);
    if (windowsBuild < kUploadHeapsBuild)
        return windowsBuild > 0 ? QStringLiteral("this PC runs Windows build %1, and GPU upload heaps need Windows 11 24H2 (build %2) or newer.").arg(windowsBuild).arg(kUploadHeapsBuild)
                                : QStringLiteral("GPU upload heaps need Windows 11 24H2 (build %1) or newer, and this PC's Windows version could not be read.").arg(kUploadHeapsBuild);
    if (vendorId != kVendorNvidia)
        return QStringLiteral("%1 is not a GeForce RTX card.").arg(gpu);
    static const QRegularExpression turing(QStringLiteral("\\bRTX\\s*20\\d\\d\\b|\\bGTX\\s*16\\d\\d\\b|\\bTITAN RTX\\b|\\bQuadro RTX\\b"),
                                           QRegularExpression::CaseInsensitiveOption);
    if (turing.match(gpuName).hasMatch())
        return QStringLiteral("%1 is an RTX 20 or GTX 16 card, which NVIDIA gives no resizable BAR support.").arg(gpu);
    if (!gpuRunsMeshShaders(vendorId, gpuName) || gpuName.contains(QLatin1String("GTX"), Qt::CaseInsensitive))
        return QStringLiteral("%1 is not a GeForce RTX 30 or newer card.").arg(gpu);
    return {};
}

QString vendorName(quint32 vendorId)
{
    switch (vendorId) {
    case kVendorNvidia: return QStringLiteral("NVIDIA");
    case kVendorAmd: return QStringLiteral("AMD");
    case kVendorIntel: return QStringLiteral("Intel");
    default: return {};
    }
}

}
