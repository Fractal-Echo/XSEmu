#include "CustomRunner.h"

#include <QCryptographicHash>
#include <QDir>
#include <QFile>
#include <QFileInfo>
#include <QJsonArray>
#include <QRegularExpression>
#include <QSet>
#include <QtEndian>

namespace CustomRunner {

QString githubRepo(const QString& url)
{
    static const QRegularExpression github(QStringLiteral(R"(\Ahttps://github\.com/([a-z0-9][a-z0-9-]{0,38})/([a-z0-9_][a-z0-9_.-]{0,99})/?\z)"),
                                          QRegularExpression::CaseInsensitiveOption);
    const auto match = github.match(url.trimmed());
    if (!match.hasMatch())
        return {};
    QString name = match.captured(2);
    if (name.endsWith(QLatin1String(".git"), Qt::CaseInsensitive))
        name.chop(4);
    return match.captured(1) + QLatin1Char('/') + name;
}

QString localDir(const QString& input)
{
    const QString trimmed = input.trimmed();
    if (trimmed.isEmpty())
        return {};
    const QDir dir(trimmed);
    if (!dir.exists())
        return {};
    return QDir::cleanPath(dir.canonicalPath());
}

bool matchesVictoryLocal(const QString& dir, bool* needsTables)
{
    static const QString tables = QStringLiteral("crates/victory-formats/src/bcpack-tables.bin");
    static const QStringList required = {QStringLiteral("Cargo.toml"), QStringLiteral("Cargo.lock"),
                                         QStringLiteral("apps/victory/Cargo.toml"), QStringLiteral("apps/victory/src/main.rs"),
                                         QStringLiteral("crates/victory-formats/Cargo.toml")};
    *needsTables = !QFileInfo::exists(QDir(dir).filePath(tables));
    for (const QString& rel : required) {
        if (!QFileInfo::exists(QDir(dir).filePath(rel)))
            return false;
    }
    return true;
}

QString gitHubRepo(const QString& dir)
{
    // The checkout's own remote, so a local runner is named by the repository it
    // came from rather than by its folder. Origin first: a fork's card names the
    // fork this copy belongs to; upstream when that is the only remote.
    QString gitDir = QDir(dir).filePath(QStringLiteral(".git"));
    if (QFileInfo(gitDir).isFile()) {
        QFile pointer(gitDir);
        if (pointer.open(QIODevice::ReadOnly)) {
            const QString line = QString::fromUtf8(pointer.readAll()).trimmed();
            if (line.startsWith(QLatin1String("gitdir:")))
                gitDir = QDir(dir).filePath(line.mid(7).trimmed());
        }
    }
    // A linked worktree's .git file points at its administrative directory, whose config is
    // empty: the shared repository's config lives where its commondir file says.
    QString configDir = gitDir;
    {
        QFile commondir(QDir(gitDir).filePath(QStringLiteral("commondir")));
        if (commondir.open(QIODevice::ReadOnly)) {
            const QString line = QString::fromUtf8(commondir.readAll()).trimmed();
            if (!line.isEmpty()) {
                const QString common = QDir::isAbsolutePath(line) ? line : QDir::cleanPath(QDir(gitDir).filePath(line));
                if (QFileInfo::exists(QDir(common).filePath(QStringLiteral("config"))))
                    configDir = common;
            }
        }
    }
    QFile config(QDir(configDir).filePath(QStringLiteral("config")));
    if (!config.open(QIODevice::ReadOnly))
        return {};
    QString section;
    QHash<QString, QString> urls;
    const QRegularExpression sectionRe(QStringLiteral(R"(^\[(.*)\]$)"));
    for (const QByteArray& raw : config.readAll().split('\n')) {
        const QString line = QString::fromUtf8(raw).trimmed();
        if (line.isEmpty() || line.startsWith(QLatin1Char(';')) || line.startsWith(QLatin1Char('#')))
            continue;
        if (const auto m = sectionRe.match(line); m.hasMatch()) {
            section = m.captured(1).trimmed().toLower();
            continue;
        }
        const int eq = line.indexOf(QLatin1Char('='));
        if (eq < 0 || section.isEmpty())
            continue;
        if (line.left(eq).trimmed().compare(QLatin1String("url"), Qt::CaseInsensitive) == 0)
            urls.insert(section, line.mid(eq + 1).trimmed());
    }
    for (const char* remote : {"origin", "upstream"}) {
        const QString key = QStringLiteral("remote \"%1\"").arg(QLatin1String(remote));
        if (!urls.contains(key))
            continue;
        const QString url = urls.value(key);
        if (!url.isEmpty()) {
            if (url.startsWith(QLatin1String("git@github.com:"))) {
                QString repo = url.mid(15);
                if (repo.endsWith(QLatin1String(".git"), Qt::CaseInsensitive))
                    repo.chop(4);
                if (!repo.isEmpty() && !repo.contains(QLatin1Char('\\')))
                    return repo;
            } else if (const QString repo = githubRepo(url); !repo.isEmpty()) {
                return repo;
            }
        }
    }
    return {};
}

// Shown on a fresh local runner until the user writes their own.
QString defaultLocalSummary()
{
    return QStringLiteral("Local Victory-compatible source build.");
}

bool matchesVictory(const QJsonObject& tree, bool* needsTables)
{
    if (tree.value(QStringLiteral("truncated")).toBool())
        return false;
    static const QString tables = QStringLiteral("crates/victory-formats/src/bcpack-tables.bin");
    QSet<QString> required = {QStringLiteral("Cargo.toml"), QStringLiteral("Cargo.lock"), QStringLiteral("apps/victory/Cargo.toml"),
                              QStringLiteral("apps/victory/src/main.rs"), QStringLiteral("crates/victory-formats/Cargo.toml")};
    *needsTables = true;
    for (const QJsonValue& item : tree.value(QStringLiteral("tree")).toArray()) {
        const QJsonObject file = item.toObject();
        const QString path = file.value(QStringLiteral("path")).toString();
        const QString mode = file.value(QStringLiteral("mode")).toString();
        const bool regular = mode == QLatin1String("100644") || mode == QLatin1String("100755");
        if (path == tables) {
            if (!regular)
                return false;
            *needsTables = false;
        }
        if (regular)
            required.remove(path);
    }
    return required.isEmpty();
}

QString precacheContract(const QByteArray& mainRs)
{
    const QString source = QString::fromUtf8(mainRs);
    // the CLI's command enum: `Warm { ... }`, or `Translate { ..., cache: bool, ... }` — the two
    // shapes the VIctory lineage uses to fill the shader cache ahead of a run
    static const QRegularExpression warm(QStringLiteral(R"(\bWarm\s*\{)"));
    static const QRegularExpression translate(QStringLiteral(R"(\bTranslate\s*\{[^}]*\bcache\b)"));
    if (warm.match(source).hasMatch())
        return QStringLiteral("warm");
    if (translate.match(source).hasMatch())
        return QStringLiteral("translate");
    return {};
}

QString launchCommand(const QByteArray& mainRs)
{
    // Play-based forks run through `play` (settings menu, preload, per-game
    // paths); older forks run through `run --execute`.
    static const QRegularExpression play(QStringLiteral(R"(\bPlay\s*[\(\{])"));
    if (play.match(QString::fromUtf8(mainRs)).hasMatch())
        return QStringLiteral("play");
    return QStringLiteral("run");
}

static void applyVictoryPrecache(RunnerSpec& spec, const QString& contract);

static void applyVictoryCli(RunnerSpec& spec, const QString& contract, bool playLineage)
{
    if (playLineage)
        // Local forks must receive the per-game/global Console choice: Whiplash's Series X
        // upscaler patching is omitted, and frame generation needs --series-s here.
        spec.launchArgs = {QStringLiteral("play"), QStringLiteral("{gameExe}"), QStringLiteral("{seriesS}")};
    else
        spec.launchArgs = {QStringLiteral("run"), QStringLiteral("{gameExe}"), QStringLiteral("--execute"),
                           QStringLiteral("--console"), QStringLiteral("{console}")};
    if (contract == QLatin1String("warm")) {
        if (playLineage) {
            // `warm` reads the game from the config the launcher writes before
            // the step; it takes no folder argument.
            spec.precache = {{{QStringLiteral("shaders"), QStringLiteral("--jobs"), QStringLiteral("{jobs}"), QStringLiteral("{gameDir}")},
                              QStringLiteral("victory-shaders"), false, RunnerSpec::PrecacheCancel::Kill, QStringLiteral("Translating shaders")},
                             {{QStringLiteral("warm"), QStringLiteral("--used"), QStringLiteral("--jobs"), QStringLiteral("{jobs}")},
                              QStringLiteral("victory-warm"), false, RunnerSpec::PrecacheCancel::Kill, QStringLiteral("Building pipelines")}};
            // A rebuild warms every known pipeline again, not just the ones earlier runs drew.
            spec.precache.back().rebuildArgs = {QStringLiteral("warm"), QStringLiteral("--again"), QStringLiteral("--jobs"), QStringLiteral("{jobs}")};
            spec.precacheMethod = QStringLiteral("victory.exe shaders + warm --used");
            spec.precacheNote = QStringLiteral("Translates the game's shaders, then builds the pipelines earlier runs used. Run the game once first so warm --used has a used-pipeline list.");
            return;
        }
    }
    applyVictoryPrecache(spec, contract);
}

static void applyVictoryPrecache(RunnerSpec& spec, const QString& contract)
{
    if (contract == QLatin1String("warm")) {
        spec.precache = {{{QStringLiteral("warm"), QStringLiteral("--jobs"), QStringLiteral("{jobs}"), QStringLiteral("{gameDir}")},
                          QStringLiteral("victory-dexnom"), false, RunnerSpec::PrecacheCancel::Kill, QStringLiteral("Translating shaders")}};
        spec.precacheMethod = QStringLiteral("victory.exe warm");
        spec.precacheNote = QStringLiteral("Translates the game's shaders and builds its compute pipelines.");
    } else if (contract == QLatin1String("translate")) {
        spec.precache = {{{QStringLiteral("translate"), QStringLiteral("--cache"), QStringLiteral("--pipelines"), QStringLiteral("--jobs"),
                           QStringLiteral("{jobs}"), QStringLiteral("{gameDir}")},
                          {}, false, RunnerSpec::PrecacheCancel::Kill, QStringLiteral("Translating shaders")}};
        spec.precacheMethod = QStringLiteral("victory.exe translate --cache --pipelines");
        spec.precacheNote = QStringLiteral("Translates the game's shaders into its cache and builds their host pipelines here.");
    }
}

std::optional<RunnerSpec> victory(const QString& repo, const QJsonObject& source)
{
    const QString commit = source.value(QStringLiteral("commit")).toString();
    const QString tree = source.value(QStringLiteral("tree")).toString();
    static const QRegularExpression sha(QStringLiteral(R"(\A[0-9a-f]{40}\z)"));
    if (githubRepo(QStringLiteral("https://github.com/") + repo) != repo || !sha.match(commit).hasMatch() || !sha.match(tree).hasMatch()
        || !source.value(QStringLiteral("needsTables")).isBool())
        return std::nullopt;

    RunnerSpec spec;
    spec.id = QStringLiteral("custom-") + QString::fromLatin1(QCryptographicHash::hash(repo.toLower().toUtf8(), QCryptographicHash::Sha256).toHex().left(20));
    spec.name = repo.section(QLatin1Char('/'), 1).left(38);
    spec.repo = repo;
    spec.badge = QStringLiteral("Custom");
    spec.summary = QStringLiteral("User-added VIctory-compatible source build.");
    spec.custom = true;
    spec.windowsOnly = true;
    spec.install = RunnerSpec::Install::BuildFromSource;
    spec.commit = commit;
    spec.tree = tree;
    spec.toolchains = {QStringLiteral("git"), QStringLiteral("msvc"), QStringLiteral("rust")};
    if (source.value(QStringLiteral("needsTables")).toBool()) {
        spec.fetches = {{QStringLiteral("https://git.gtahub.st/github/Marvisak--VIctory/raw/commit/2849477415a46f5a079c85cf3e64a3dff32f713c/crates/victory-formats/src/bcpack-tables.bin"),
                         QStringLiteral("1f1d4760419202bb5672f0c428ce51e456b5d08fbaec8f371d043fd94e01c36b"), QStringLiteral("crates/victory-formats/src/bcpack-tables.bin")}};
    }
    spec.buildSteps = {{QStringLiteral("cargo"), QStringLiteral("build"), QStringLiteral("--locked"), QStringLiteral("--release"), QStringLiteral("--target"),
                        QStringLiteral("x86_64-pc-windows-msvc"), QStringLiteral("--target-dir"), QStringLiteral("{targetDir}"),
                        QStringLiteral("-p"), QStringLiteral("victory"), QStringLiteral("--bin"), QStringLiteral("victory")}};
    spec.executable = QStringLiteral("victory.exe");
    spec.artifacts = {{QStringLiteral("x86_64-pc-windows-msvc/release/victory.exe"), spec.executable}};
    spec.cacheDir = QStringLiteral("{runnerDir}/cache");
    spec.environment = {{QStringLiteral("VICTORY_CONFIG"), QStringLiteral("{runnerDir}/data/victory.toml")},
                        {QStringLiteral("VICTORY_CACHE_DIR"), spec.cacheDir},
                        {QStringLiteral("VICTORY_DATA_DIR"), QStringLiteral("{runnerDir}/data")}};
    spec.configFile = spec.environment.first().second;
    spec.configPaths = {{QStringLiteral("game_dir"), QStringLiteral("{gameDir}"), false},
                        {QStringLiteral("cache_dir"), spec.cacheDir, true},
                        {QStringLiteral("data_dir"), QStringLiteral("{runnerDir}/data"), true}};
    // forks differ: the import read the fork's own CLI at the pinned commit and recorded which
    // pre-cache command and which launch command it has, so the steps are that fork's own
    // commands and a fork with neither gets none
    const QString contract = source.value(QStringLiteral("precache")).toString();
    applyVictoryCli(spec, contract, source.value(QStringLiteral("play")).toBool(false));
    spec.clearEnvironment = {QStringLiteral("VICTORY_KEYS")};
    return spec;
}

std::optional<RunnerSpec> victoryLocal(const QString& name, const QString& dir, const QJsonObject& source)
{
    if (!source.value(QStringLiteral("needsTables")).isBool())
        return std::nullopt;
    RunnerSpec spec;
    spec.id = QStringLiteral("custom-local-") + QString::fromLatin1(QCryptographicHash::hash(dir.toLower().toUtf8(), QCryptographicHash::Sha256).toHex().left(20));
    spec.name = name.left(38);
    // The folder's own GitHub remote when it has one, so the card names the repository
    // instead of a fake URL; empty when it is no GitHub checkout (the card then shows
    // the folder).
    spec.repo = gitHubRepo(dir);
    spec.badge = QStringLiteral("Custom local");
    // The user's own words when they wrote some at import or later; the stock
    // line until then.
    const QString summary = source.value(QStringLiteral("summary")).toString().trimmed().left(kLocalSummaryMaxLength);
    spec.summary = summary.isEmpty() ? defaultLocalSummary() : summary;
    spec.custom = true;
    spec.windowsOnly = true;
    spec.install = RunnerSpec::Install::BuildFromSource;
    spec.localSource = dir;
    // A Victory source build needs the Agility runtime on Windows 10, like the curated
    // source-built Victory runners: without it the inbox Direct3D 12 stops at shader model
    // 6.5 and refuses the translated pipelines. Declaring it warns on the card and makes
    // installs, rebuilds and moves carry a placed copy forward.
    spec.runtimeFile = QStringLiteral("D3D12/D3D12Core.dll");
    spec.toolchains = {QStringLiteral("msvc"), QStringLiteral("rust")};
    const LocalBuild build = readLocalBuild(dir);
    if (source.value(QStringLiteral("needsTables")).toBool()) {
        spec.fetches = {{QStringLiteral("https://raw.githubusercontent.com/Marvisak/VIctory/2849477415a46f5a079c85cf3e64a3dff32f713c/crates/victory-formats/src/bcpack-tables.bin"),
                         QStringLiteral("1f1d4760419202bb5672f0c428ce51e456b5d08fbaec8f371d043fd94e01c36b"), QStringLiteral("crates/victory-formats/src/bcpack-tables.bin")}};
    }
    spec.buildSteps = {{QStringLiteral("cargo"), QStringLiteral("build"), QStringLiteral("--locked"), QStringLiteral("--release"), QStringLiteral("--target"),
                        QStringLiteral("x86_64-pc-windows-msvc"), QStringLiteral("--target-dir"), QStringLiteral("{targetDir}"),
                        QStringLiteral("-p"), build.package, QStringLiteral("--bin"), build.binary}};
    spec.executable = build.binary + QStringLiteral(".exe");
    spec.artifacts = {{QStringLiteral("x86_64-pc-windows-msvc/release/") + spec.executable, spec.executable}};
    const auto localContract = readLocalContract(dir);
    if (localContract && localContract->getD3d12) {
        spec.runtimeFetchArgs = {QStringLiteral("get-d3d12")};
        spec.runtimeHint = QStringLiteral("Run %1 get-d3d12 in the D3D12 folder named above, or put Microsoft's D3D12Core.dll there. "
                                          "The fork's getter fetches the Agility SDK version it was tested with.").arg(spec.executable);
    } else {
        // Whiplash and older forks only document manual placement; the launcher fetches the same
        // SDK itself instead of telling the user to do it by hand.
        spec.runtimeFetchFromNuget = true;
        spec.runtimeHint = QStringLiteral("The launcher fetches Microsoft's D3D12 Agility SDK into the D3D12 folder named above on Windows 10. "
                                          "If that fails, put Microsoft's D3D12Core.dll there by hand.");
    }
    spec.cacheDir = QStringLiteral("{runnerDir}/cache");
    spec.environment = {{QStringLiteral("VICTORY_CONFIG"), QStringLiteral("{runnerDir}/data/victory.toml")},
                        {QStringLiteral("VICTORY_CACHE_DIR"), spec.cacheDir},
                        {QStringLiteral("VICTORY_DATA_DIR"), QStringLiteral("{runnerDir}/data")}};
    spec.configFile = spec.environment.first().second;
    spec.configPaths = {{QStringLiteral("game_dir"), QStringLiteral("{gameDir}"), false},
                        {QStringLiteral("cache_dir"), spec.cacheDir, true},
                        {QStringLiteral("data_dir"), QStringLiteral("{runnerDir}/data"), true}};
    const QString contract = source.value(QStringLiteral("precache")).toString();
    applyVictoryCli(spec, contract, source.value(QStringLiteral("play")).toBool(false));
    spec.clearEnvironment = {QStringLiteral("VICTORY_KEYS")};
    return spec;
}

LocalBuild readLocalBuild(const QString& dir)
{
    LocalBuild build{QStringLiteral("victory"), QStringLiteral("victory")};
    QFile manifest(QDir(dir).filePath(QStringLiteral("apps/victory/Cargo.toml")));
    if (!manifest.open(QIODevice::ReadOnly))
        return build;
    QString section;
    bool binaryNamed = false;
    for (const QByteArray& raw : manifest.readAll().split('\n')) {
        const QString line = QString::fromUtf8(raw).trimmed();
        if (line.startsWith(QLatin1Char('[')) && line.endsWith(QLatin1Char(']'))) {
            section = line;
            continue;
        }
        const int eq = line.indexOf(QLatin1Char('='));
        if (eq < 0 || line.left(eq).trimmed() != QLatin1String("name"))
            continue;
        const QString value = line.mid(eq + 1).trimmed();
        if (value.isEmpty())
            continue;
        const QString name = value.startsWith(QLatin1Char('"')) && value.endsWith(QLatin1Char('"')) ? value.mid(1, value.size() - 2) : value;
        if (section.isEmpty() || section == QLatin1String("[package]")) {
            build.package = name;
        } else if (section == QLatin1String("[[bin]]")) {
            build.binary = name;
            binaryNamed = true;
        }
    }
    // with no [[bin]] of its own, Cargo names the package's binary after the package
    if (!binaryNamed)
        build.binary = build.package;
    return build;
}

std::optional<LocalContract> readLocalContract(const QString& dir)
{
    QFile mainRs(QDir(dir).filePath(QStringLiteral("apps/victory/src/main.rs")));
    if (!mainRs.open(QIODevice::ReadOnly))
        return std::nullopt;
    const QByteArray source = mainRs.readAll();
    LocalContract contract;
    contract.play = launchCommand(source) == QLatin1String("play");
    static const QRegularExpression getter(QStringLiteral(R"(\bget[-_]?d3d12\b)"), QRegularExpression::CaseInsensitiveOption);
    contract.getD3d12 = getter.match(QString::fromUtf8(source)).hasMatch();
    contract.precache = precacheContract(source);
    return contract;
}

QJsonObject resolveLocalSource(const QString& dir, const QJsonObject& source)
{
    // The folder as it is now decides the contract and the fetch set, not the import-time
    // values: a tables file the user added or removed since import changes whether the build
    // fetches one, so a rebuild never deletes and replaces a file the user placed themselves.
    // needsTables is refreshed even when the workspace is otherwise invalid; only a folder
    // that cannot be read at all keeps the stored values.
    if (!QDir(dir).exists())
        return source;
    QJsonObject resolved = source;
    bool needsTables = resolved.value(QStringLiteral("needsTables")).toBool();
    const bool valid = CustomRunner::matchesVictoryLocal(dir, &needsTables);
    resolved.insert(QStringLiteral("needsTables"), needsTables);
    if (!valid)
        return resolved;
    const auto contract = readLocalContract(dir);
    if (!contract)
        return resolved;
    resolved.insert(QStringLiteral("play"), contract->play);
    if (contract->precache.isEmpty())
        resolved.remove(QStringLiteral("precache"));
    else
        resolved.insert(QStringLiteral("precache"), contract->precache);
    return resolved;
}

bool isWindowsExecutable(const QString& path)
{
    const QFileInfo info(path);
    QFile f(path);
    if (!info.isFile() || info.isSymLink() || !f.open(QIODevice::ReadOnly))
        return false;
    const QByteArray dos = f.read(64);
    if (dos.size() != 64 || !dos.startsWith("MZ"))
        return false;
    const quint32 offset = qFromLittleEndian<quint32>(dos.constData() + 60);
    if (offset < 64 || !f.seek(offset))
        return false;
    const QByteArray pe = f.read(26);
    if (pe.size() != 26 || !pe.startsWith(QByteArray("PE\0\0\x64\x86", 6)))
        return false;
    const quint16 flags = qFromLittleEndian<quint16>(pe.constData() + 22);
    return (flags & 2) != 0 && (flags & 0x2000) == 0 && qFromLittleEndian<quint16>(pe.constData() + 24) == 0x20b;
}

}
