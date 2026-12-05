#include "Runner.h"

#include "Paths.h"

#ifdef Q_OS_WIN
#include <windows.h>
#endif

#include <QDir>
#include <QFile>
#include <QFileInfo>
#include <QJsonDocument>
#include <QJsonObject>
#include <QSaveFile>
#include <QThread>
#include <QUrl>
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

namespace {

// Forges people know by a name rather than their host. The community mirror keeps copies of runners
// whose own homes are gone.
struct NamedForge {
    QString host;
    QString name;
};

const QList<NamedForge>& namedForges()
{
    static const QList<NamedForge> forges{{QUrl(QStringLiteral("https://git.gtahub.st")).host(), QStringLiteral("community mirror")}};
    return forges;
}

QString forgeAlias(const QString& host)
{
    for (const NamedForge& forge : namedForges())
        if (host.compare(forge.host, Qt::CaseInsensitive) == 0)
            return forge.name;
    return {};
}

} // namespace

QString RunnerSpec::forgeName() const
{
    if (forge.isEmpty())
        return QStringLiteral("GitHub");
    const QString host = QUrl(forge).host();
    const QString alias = forgeAlias(host);
    return alias.isEmpty() ? host : QStringLiteral("the %1").arg(alias);
}

QString RunnerSpec::placeLabel(const QUrl& url)
{
    const QString alias = forgeAlias(url.host());
    if (alias.isEmpty())
        return url.host() + url.path();
    const QString path = url.path().mid(1);
    return path.isEmpty() ? alias : QStringLiteral("%1: %2").arg(alias, path);
}

QString RunnerSpec::forPeople(const QString& text)
{
    QString out = text;
    for (const NamedForge& forge : namedForges()) {
        const QRegularExpression address(QStringLiteral(R"((?<![\w.-])(?:https?://)?%1(?![\w-]|\.\w)(/[^\s'"<>]*)?)").arg(QRegularExpression::escape(forge.host)),
                                         QRegularExpression::CaseInsensitiveOption);
        QString replaced;
        qsizetype at = 0;
        for (auto it = address.globalMatch(out); it.hasNext();) {
            const QRegularExpressionMatch m = it.next();
            replaced += out.mid(at, m.capturedStart() - at);
            replaced += placeLabel(QUrl(QStringLiteral("https://") + forge.host + m.captured(1)));
            at = m.capturedEnd();
        }
        out = replaced + out.mid(at);
    }
    return out;
}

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
    return placeLabel(QUrl(repo.isEmpty() ? downloadUrl() : repoUrl()));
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
                   || this->name.contains(QLatin1String("victory"), Qt::CaseInsensitive)
                   || repo.contains(QLatin1String("victory"), Qt::CaseInsensitive) || id.startsWith(QLatin1String("victory"));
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

namespace {

bool isLink(const QFileInfo& fi) { return fi.isSymLink() || fi.isJunction(); }

// Deletes path and what is under it without going through a link: a link is removed, never what it
// points at.
bool removeTree(const QString& path)
{
    const QFileInfo fi(path);
    if (isLink(fi))
        return QFile::remove(path) || QDir().rmdir(path);
    if (!fi.isDir())
        return QFile::remove(path);
    bool ok = true;
    for (const QFileInfo& entry : QDir(path).entryInfoList(QDir::AllEntries | QDir::NoDotAndDotDot | QDir::Hidden | QDir::System))
        ok = removeTree(entry.filePath()) && ok;
    return QDir().rmdir(path) && ok;
}

} // namespace

QString RunnerSpec::clearCachesOfOtherVersions() const
{
    if (clearOnVersionChange.isEmpty())
        return {};
    const QDir dir(dataDir());
    QFile record(dir.filePath(QStringLiteral("runner.json")));
    if (!record.open(QIODevice::ReadOnly))
        return {};
    const QString version = QJsonDocument::fromJson(record.readAll()).object().value(QLatin1String("version")).toString();
    if (version.isEmpty())
        return {};
    const QString marker = dir.filePath(QStringLiteral("caches-version"));
    QFile last(marker);
    if (last.open(QIODevice::ReadOnly) && QString::fromUtf8(last.readAll()).trimmed() == version)
        return {};
    last.close();
    for (const QString& folder : clearOnVersionChange) {
        const bool inInstall = folder.startsWith(QLatin1String("{installDir}/"));
        QString path = inInstall ? installDir() : dataDir();
        const QStringList parts = folder.mid(folder.indexOf(QLatin1Char('/')) + 1).split(QRegularExpression(QStringLiteral("[/\\\\]")), Qt::SkipEmptyParts);
        // a folder reached through a link below the runner's own (a cache moved elsewhere) is left alone
        bool throughLink = inInstall && isLink(QFileInfo(path));
        if (parts.isEmpty() || QDir::cleanPath(QDir(path).filePath(parts.join(QLatin1Char('/')))) == QDir::cleanPath(path))
            continue; // never the runner's folder or its install itself
        for (int i = 0; i < parts.size() && !throughLink; ++i) {
            path = QDir(path).filePath(parts.at(i));
            throughLink = i + 1 < parts.size() && isLink(QFileInfo(path));
        }
        const QFileInfo fi(path);
        if (throughLink || (!fi.exists() && !fi.isSymLink()))
            continue;
        if (!removeTree(path))
            return QStringLiteral("XSEmu Launcher could not empty %1 before the first run of %2 %3. Close anything that has files open in it and try again.")
                .arg(QDir::toNativeSeparators(path), name, version);
    }
    QSaveFile out(marker);
    if (!out.open(QIODevice::WriteOnly) || out.write(version.toUtf8() + '\n') < 0 || !out.commit())
        return QStringLiteral("XSEmu Launcher could not write %1: %2").arg(QDir::toNativeSeparators(marker), out.errorString());
    return {};
}

QString RunnerSpec::cloneUrl() const
{
    if (repo.contains(QLatin1String("://")) || QDir::isAbsolutePath(repo))
        return repo; // a feed may point at a local repository
    return repoUrl() + QStringLiteral(".git");
}

QStringList RunnerSpec::fetchUrls() const
{
    QStringList urls = remotes.isEmpty() ? QStringList{cloneUrl()} : remotes;
    for (const RunnerSpec& home : homes().mid(1)) {
        const QString url = home.cloneUrl();
        if (!home.repo.isEmpty() && !urls.contains(url, Qt::CaseInsensitive))
            urls << url;
    }
    return urls;
}

QList<RunnerSpec> RunnerSpec::homes() const
{
    QList<RunnerSpec> out{*this};
    out.first().mirrors.clear();
    for (const Mirror& mirror : mirrors) {
        RunnerSpec home = out.first();
        home.forge = mirror.forge;
        home.repo = mirror.repo;
        home.assetUrl = mirror.assetUrl;
        out << home;
    }
    return out;
}

QStringList RunnerSpec::downloadUrls() const
{
    QStringList urls;
    for (const RunnerSpec& home : homes()) {
        if (home.repo.isEmpty() && home.assetUrl.isEmpty())
            continue;
        const QString url = home.downloadUrl();
        if (!urls.contains(url, Qt::CaseInsensitive))
            urls << url;
    }
    return urls;
}

QString RunnerSpec::labelFor(const QString& url) const
{
    // Only a mirror gets its own label: the runner's own repository, its assetUrl and its remotes all
    // count as the runner's own home.
    if (remotes.contains(url, Qt::CaseInsensitive))
        return sourceLabel();
    const QList<RunnerSpec> all = homes();
    for (qsizetype i = 0; i < all.size(); ++i) {
        const RunnerSpec& home = all.at(i);
        const bool served = (!home.repo.isEmpty() || !home.assetUrl.isEmpty()) && url.compare(home.downloadUrl(), Qt::CaseInsensitive) == 0;
        const bool inRepo = !home.repo.isEmpty() && (url.startsWith(home.repoUrl() + QLatin1Char('/'), Qt::CaseInsensitive)
                                                     || url.compare(home.cloneUrl(), Qt::CaseInsensitive) == 0);
        if (inRepo || (served && (i == 0 || !home.repo.isEmpty())))
            return home.sourceLabel();
        if (served) {
            const QUrl parsed(url); // a mirror that is only a download address
            return parsed.host().isEmpty() ? url : placeLabel(parsed);
        }
    }
    return sourceLabel();
}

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
