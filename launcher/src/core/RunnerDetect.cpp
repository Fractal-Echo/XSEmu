#include "RunnerDetect.h"

#include "Paths.h"
#include "WineLauncher.h"

#include <QCryptographicHash>
#include <QDir>
#include <QDirIterator>
#include <QFile>
#include <QCoreApplication>
#include <QFileInfo>
#include <QJsonDocument>
#include <QJsonObject>
#include <QRegularExpression>
#include <QSet>
#include <QStandardPaths>
#include <QPointer>
#include <QStorageInfo>
#include <QThreadPool>

#include <algorithm>
#include <memory>

#ifdef Q_OS_WIN
#include <windows.h>
#endif

namespace {

using namespace RunnerDetect;

QString clean(const QString& path) { return path.isEmpty() ? QString() : QDir::cleanPath(QDir::fromNativeSeparators(path)); }

// A path as the file system tells paths apart.
QString pathKey(const QString& path)
{
#ifdef Q_OS_WIN
    return clean(path).toCaseFolded();
#else
    return clean(path);
#endif
}

bool inside(const QString& path, const QString& dir)
{
    const QString p = pathKey(path);
    const QString d = pathKey(dir);
    return !d.isEmpty() && (p == d || p.startsWith(d.endsWith(QLatin1Char('/')) ? d : d + QLatin1Char('/')));
}

bool endsWithPath(const QString& path, const QString& rel)
{
    return pathKey(path).endsWith(QLatin1Char('/') + pathKey(rel).toLower(), Qt::CaseInsensitive);
}

QString baseName(const QString& rel) { return clean(rel).section(QLatin1Char('/'), -1); }

QString sha256(const QString& path)
{
    QFile f(path);
    QCryptographicHash h(QCryptographicHash::Sha256);
    if (!f.open(QIODevice::ReadOnly) || !h.addData(&f))
        return {};
    return QString::fromLatin1(h.result().toHex());
}

bool has(const QString& dir, const QString& name) { return QFileInfo(QDir(dir).filePath(name)).isFile(); }

// The first lines of a small text file: enough for a build note's marks.
QString head(const QString& dir, const QString& name)
{
    QFile f(QDir(dir).filePath(name));
    if (!f.open(QIODevice::ReadOnly))
        return {};
    return QString::fromUtf8(f.read(4096));
}

bool says(const QString& dir, const QString& name, const QString& text) { return head(dir, name).contains(text, Qt::CaseInsensitive); }

// What a runner's package carries beside its program, by catalog id: how two builds with the same
// program name (bin\larp.exe) are told apart when the program is not the pinned one.
bool marked(const QString& id, const QString& pkg)
{
    if (id == QLatin1String("larp-gimzzy"))
        return has(pkg, QStringLiteral("COPYRIGHT-GIMZZY.txt")) || has(pkg, QStringLiteral("change-cache.cmd"));
    if (id == QLatin1String("larp-community-amd"))
        return says(pkg, QStringLiteral("BUILD.txt"), QStringLiteral("Windows AMD"));
    if (id == QLatin1String("larp-community"))
        return (has(pkg, QStringLiteral("controls.example.ini")) || says(pkg, QStringLiteral("BUILD.txt"), QStringLiteral("Community")))
            && !says(pkg, QStringLiteral("BUILD.txt"), QStringLiteral("Windows AMD"));
    if (id == QLatin1String("larp-amd"))
        return has(pkg, QStringLiteral("launcher.cmd")) || says(pkg, QStringLiteral("BUILD.txt"), QStringLiteral("larp-amd"));
    if (id == QLatin1String("larp"))
        return says(pkg, QStringLiteral("XSEMU-PACKAGE.txt"), QStringLiteral("repackaging of larp ")) || says(pkg, QStringLiteral("BUILD.txt"), QStringLiteral("cross-built"));
    if (id == QLatin1String("sandbar"))
        return says(pkg, QStringLiteral("SOURCE.txt"), QStringLiteral("SandBar"));
    return false;
}

bool isDir(const QString& path) { return !path.isEmpty() && QFileInfo(path).isDir(); }

// Where a standalone install keeps its data\ and cache\, as its own scripts set them.
void placeHome(Install& found, const Places& places)
{
    found.home = found.folder;
    // an install inside a Wine prefix keeps its home in that prefix's AppData, as on Windows
    const std::optional<Places::Prefix> prefix = places.prefixOf(found.folder);
    const QString appData = prefix ? prefix->appData : places.appData;
    const QString localAppData = prefix ? prefix->localAppData : places.localAppData;
    const QString victory = localAppData.isEmpty() ? QString() : QDir(localAppData).filePath(QStringLiteral("victory"));
    if (found.runnerId.startsWith(QLatin1String("larp")) && found.runnerId != QLatin1String("larp-gimzzy") && isDir(QDir(found.folder).filePath(QStringLiteral("linux")))
        && !places.larpLinuxHome.isEmpty() && isDir(QDir(places.larpLinuxHome).filePath(QStringLiteral("data")))) {
        // a Linux package run by its own linux/run.sh: LARP_DATA_DIR is <LARP_LINUX_DATA>/data and
        // LARP_CACHE_DIR is LARP_LINUX_CACHE
        found.home = places.larpLinuxHome;
        if (isDir(places.larpLinuxCache) && pathKey(places.larpLinuxCache) != pathKey(QDir(found.home).filePath(QStringLiteral("cache"))))
            found.cache = clean(places.larpLinuxCache);
    } else if (found.runnerId == QLatin1String("larp-gimzzy")) {
        // bin\launch.ps1: LARP_DATA_DIR is %APPDATA%\GimzzyLarp\data (data\ beside the package is copied
        // there at its first start); the shader cache is the folder %APPDATA%\GimzzyLarp\cache-dir.txt
        // names, or cache\ in the package ("default", or not asked yet)
        const QString gimzzy = appData.isEmpty() ? QString() : QDir(appData).filePath(QStringLiteral("GimzzyLarp"));
        if (isDir(QDir(gimzzy).filePath(QStringLiteral("data"))))
            found.home = gimzzy;
        QString cache = QDir(found.folder).filePath(QStringLiteral("cache"));
        const QString saved = head(gimzzy, QStringLiteral("cache-dir.txt")).section(QLatin1Char('\n'), 0, 0).trimmed();
        if (!saved.isEmpty() && saved.compare(QLatin1String("default"), Qt::CaseInsensitive) != 0 && QDir::isAbsolutePath(QDir::fromNativeSeparators(saved)))
            cache = saved;
        if (pathKey(cache) != pathKey(QDir(found.home).filePath(QStringLiteral("cache"))))
            found.cache = clean(cache);
    } else if (found.runnerId == QLatin1String("darner")) {
        // DARNER_HOME's default; its first start moves %LOCALAPPDATA%\victory there
        const QString darner = localAppData.isEmpty() ? QString() : QDir(localAppData).filePath(QStringLiteral("darner"));
        found.home = isDir(darner) ? darner : isDir(victory) ? victory : found.folder;
    } else if (found.runnerId == QLatin1String("sandbar") || found.runnerId == QLatin1String("victory-lite")) {
        // VICTORY_HOME's default, which every VIctory build shares
        if (isDir(victory))
            found.home = victory;
    }
    found.home = clean(found.home);
}

const RunnerSpec* findSpec(const QList<const RunnerSpec*>& specs, const QString& id)
{
    for (const RunnerSpec* s : specs) {
        if (s && s->id == id)
            return s;
    }
    return nullptr;
}

bool detectable(const RunnerSpec* s) { return s && !s->shipsWithLauncher() && !s->custom && !s->executable.isEmpty(); }

QString readGameDir(const QString& file)
{
    static const QRegularExpression line(QStringLiteral("^\\s*game_dir\\s*=\\s*\"?([^\"\\r\\n]+?)\"?\\s*$"), QRegularExpression::MultilineOption);
    QFile f(file);
    if (!f.open(QIODevice::ReadOnly))
        return {};
    const auto m = line.match(QString::fromUtf8(f.read(1 << 16)));
    if (!m.hasMatch())
        return {};
    QString value = m.captured(1).trimmed();
    value.replace(QLatin1String("\\\\"), QLatin1String("\\"));
    return clean(value);
}

QString gameRoot(const QString& dir)
{
    if (dir.isEmpty() || !QDir::isAbsolutePath(dir))
        return {};
    for (QString d = dir, last; !d.isEmpty() && d != last; last = d, d = QFileInfo(d).absolutePath()) {
        if (has(d, QStringLiteral("MicrosoftGame.config")))
            return clean(d);
        if (pathKey(d) != pathKey(dir))
            break; // the folder named and the one above it
    }
    return {};
}

void addGame(Result& r, QSet<QString>& seen, const QString& dir)
{
    if (!dir.isEmpty() && !seen.contains(pathKey(dir))) {
        seen.insert(pathKey(dir));
        r.games << dir;
    }
}

void addSaves(Result& r, QSet<QString>& seen, const QString& label, const QString& data)
{
    if (data.isEmpty() || seen.contains(pathKey(data)))
        return;
    const int count = saveCount(data);
    if (count == 0)
        return;
    seen.insert(pathKey(data));
    r.saves << SaveHome{label, clean(data), count};
}

bool skippedName(const QString& name)
{
    static const QStringList names = {QStringLiteral("Windows"),         QStringLiteral("Program Files"), QStringLiteral("Program Files (x86)"),
                                      QStringLiteral("ProgramData"),     QStringLiteral("$Recycle.Bin"),  QStringLiteral("System Volume Information"),
                                      QStringLiteral("node_modules"),    QStringLiteral(".git"),          QStringLiteral("shader-replace"),
                                      QStringLiteral("WindowsApps"),     QStringLiteral("AppData"),       QStringLiteral("cache")};
    return names.contains(name, Qt::CaseInsensitive);
}

}

QString RunnerDetect::Install::dataDir() const { return QDir(home).filePath(QStringLiteral("data")); }

RunnerDetect::Places RunnerDetect::Places::thisPc()
{
    Places p;
    for (const auto location : {QStandardPaths::DownloadLocation, QStandardPaths::DesktopLocation, QStandardPaths::DocumentsLocation}) {
        const QString dir = QStandardPaths::writableLocation(location);
        if (!dir.isEmpty() && !p.shallow.contains(dir))
            p.shallow << clean(dir);
    }
    p.shallow << clean(QDir::home().filePath(QStringLiteral("Games")));
#ifdef Q_OS_WIN
    p.appData = clean(qEnvironmentVariable("APPDATA"));
    p.localAppData = clean(qEnvironmentVariable("LOCALAPPDATA"));
    for (const QStorageInfo& volume : QStorageInfo::mountedVolumes()) {
        const QString root = volume.rootPath();
        if (!volume.isValid() || !volume.isReady() || GetDriveTypeW(reinterpret_cast<const wchar_t*>(QDir::toNativeSeparators(root).utf16())) != DRIVE_FIXED)
            continue;
        p.drives << clean(root);
        for (const QString& name : {QStringLiteral("Games"), QStringLiteral("XboxGames")})
            p.shallow << clean(QDir(root).filePath(name));
    }
#else
    p.appData = clean(QStandardPaths::writableLocation(QStandardPaths::GenericConfigLocation));
    p.localAppData = clean(Paths::localAppDataDir());
#endif
#ifdef Q_OS_LINUX
    const Places here = linuxPc(QProcessEnvironment::systemEnvironment(), Paths::launcherDataDir());
    for (const QString& dir : here.shallow) {
        if (!p.shallow.contains(dir))
            p.shallow << dir;
    }
    p.skip << here.skip;
    p.prefixes = here.prefixes;
    p.larpLinuxHome = here.larpLinuxHome;
    p.larpLinuxCache = here.larpLinuxCache;
#endif
    p.skip << Paths::runnersDir();
    return p;
}

RunnerDetect::Places RunnerDetect::Places::linuxPc(const QProcessEnvironment& env, const QString& launcherData)
{
    Places p;
    const QString home = env.value(QStringLiteral("HOME"), QDir::homePath());
    QString data = env.value(QStringLiteral("XDG_DATA_HOME"));
    if (data.isEmpty())
        data = home + QStringLiteral("/.local/share");
    QString cache = env.value(QStringLiteral("XDG_CACHE_HOME"));
    if (cache.isEmpty())
        cache = home + QStringLiteral("/.cache");
    for (const char* name : {"Games", "Downloads", "Desktop", "Documents"})
        p.shallow << clean(QDir(home).filePath(QLatin1String(name)));
    p.shallow << clean(data);
    // what ~/.local/share holds that is never a runner install: the Steam client's games and caches,
    // the bin, Flatpak's apps, and the launcher's own data but its prefixes, which a player may unpack a
    // runner or a game into
    p.skip << clean(QDir(data).filePath(QStringLiteral("Trash"))) << clean(QDir(data).filePath(QStringLiteral("flatpak")))
           << clean(QDir(data).filePath(QStringLiteral("containers")));
    for (const QFileInfo& own : QDir(launcherData).entryInfoList(QDir::AllEntries | QDir::NoDotAndDotDot | QDir::Hidden)) {
        if (own.fileName() != QLatin1String("prefixes"))
            p.skip << clean(own.filePath());
    }
    QStringList candidates;
    for (const QFileInfo& dir : QDir(QDir(launcherData).filePath(QStringLiteral("prefixes"))).entryInfoList(QDir::Dirs | QDir::NoDotAndDotDot))
        candidates << QDir(dir.filePath()).filePath(QStringLiteral("pfx"));
    for (const QString& root : WineLauncher::steamRoots(env)) {
        QStringList libraries{root};
        for (const char* vdf : {"/steamapps/libraryfolders.vdf", "/config/libraryfolders.vdf"}) {
            QFile f(root + QLatin1String(vdf));
            if (f.open(QIODevice::ReadOnly))
                libraries << WineLauncher::libraryFolders(QString::fromUtf8(f.readAll()));
        }
        for (const QString& library : std::as_const(libraries)) {
            for (const char* sub : {"common", "shadercache", "downloading", "temp", "workshop"})
                p.skip << clean(QDir(library).filePath(QStringLiteral("steamapps/") + QLatin1String(sub)));
            for (const QFileInfo& app : QDir(QDir(library).filePath(QStringLiteral("steamapps/compatdata"))).entryInfoList(QDir::Dirs | QDir::NoDotAndDotDot))
                candidates << QDir(app.filePath()).filePath(QStringLiteral("pfx"));
        }
    }
    candidates << QDir(home).filePath(QStringLiteral(".wine")) << QDir(data).filePath(QStringLiteral("larp/pfx/pfx"));
    QStringList seen;
    const QString user = env.value(QStringLiteral("USER"));
    for (const QString& candidate : std::as_const(candidates)) {
        const QString driveC = QDir(candidate).filePath(QStringLiteral("drive_c"));
        const QString real = QFileInfo(driveC).canonicalFilePath();
        if (real.isEmpty() || seen.contains(real))
            continue;
        seen << real;
        // Proton's steamuser, else this account's, else the profile the prefix has (a copied prefix)
        QString users = QDir(driveC).filePath(QStringLiteral("users/steamuser"));
        if (!isDir(users) && !user.isEmpty())
            users = QDir(driveC).filePath(QStringLiteral("users/") + user);
        if (!isDir(users)) {
            static const QStringList shared{QStringLiteral("Public"), QStringLiteral("Default"), QStringLiteral("Default User"), QStringLiteral("All Users")};
            for (const QString& profile : QDir(QDir(driveC).filePath(QStringLiteral("users"))).entryList(QDir::Dirs | QDir::NoDotAndDotDot, QDir::Name)) {
                if (!shared.contains(profile, Qt::CaseInsensitive)) {
                    users = QDir(driveC).filePath(QStringLiteral("users/") + profile);
                    break;
                }
            }
        }
        p.prefixes << Prefix{clean(driveC), clean(QDir(users).filePath(QStringLiteral("AppData/Roaming"))), clean(QDir(users).filePath(QStringLiteral("AppData/Local")))};
        for (const char* name : {"Downloads", "Desktop", "Documents"}) {
            const QString dir = QDir(users).filePath(QLatin1String(name));
            if (isDir(dir))
                p.shallow << clean(dir);
        }
        if (isDir(QDir(driveC).filePath(QStringLiteral("Games"))))
            p.shallow << clean(QDir(driveC).filePath(QStringLiteral("Games")));
    }
    p.larpLinuxHome = clean(QDir(data).filePath(QStringLiteral("larp")));
    p.larpLinuxCache = clean(QDir(cache).filePath(QStringLiteral("larp")));
    return p;
}

std::optional<RunnerDetect::Places::Prefix> RunnerDetect::Places::prefixOf(const QString& path) const
{
    // through links too: ~/.wine may be a link to the folder a scan was pointed at
    const QString real = QFileInfo(path).canonicalFilePath();
    for (const Prefix& prefix : prefixes) {
        const QString driveC = QFileInfo(prefix.driveC).canonicalFilePath();
        if (inside(path, prefix.driveC) || (!real.isEmpty() && !driveC.isEmpty() && inside(real, driveC)))
            return prefix;
    }
    return std::nullopt;
}

RunnerDetect::Places RunnerDetect::Places::folder(const QString& dir)
{
    Places p = thisPc();
    p.shallow = {clean(dir)};
    p.drives.clear();
    return p;
}

int RunnerDetect::saveCount(const QString& data)
{
    int count = 0;
    for (const QFileInfo& title : QDir(data).entryInfoList(QDir::Dirs | QDir::NoDotAndDotDot)) {
        for (const QFileInfo& user : QDir(QDir(title.filePath()).filePath(QStringLiteral("saves"))).entryInfoList(QDir::Dirs | QDir::NoDotAndDotDot)) {
            for (const QFileInfo& scid : QDir(user.filePath()).entryInfoList(QDir::Dirs | QDir::NoDotAndDotDot))
                count += int(QDir(scid.filePath()).entryList(QDir::Dirs | QDir::NoDotAndDotDot).size());
        }
    }
    return count;
}

QString RunnerDetect::configuredGame(const QString& folder)
{
    for (const QString& file : {QStringLiteral("options.ini"), QStringLiteral("data/victory.toml"), QStringLiteral("victory.toml")}) {
        const QString root = gameRoot(readGameDir(QDir(folder).filePath(file)));
        if (!root.isEmpty())
            return root;
    }
    return {};
}

std::optional<RunnerDetect::Install> RunnerDetect::identify(const QString& exe, const Places& places, const QList<const RunnerSpec*>& specs)
{
    const QFileInfo program(exe);
    if (!program.isFile())
        return std::nullopt;
    const QString path = clean(program.absoluteFilePath());
    const QString dir = clean(program.absolutePath());
    Install found;
    found.executable = path;
    found.folder = QFileInfo(dir).fileName().compare(QLatin1String("bin"), Qt::CaseInsensitive) == 0 ? clean(QFileInfo(dir).absolutePath()) : dir;

    // a runner folder an XSEmu copy kept: its install record says what it is
    QString up = dir;
    for (int i = 0; i < 3 && !up.isEmpty(); ++i, up = clean(QFileInfo(up).absolutePath())) {
        if (!has(up, QStringLiteral("runner.json")))
            continue;
        QFile f(QDir(up).filePath(QStringLiteral("runner.json")));
        if (!f.open(QIODevice::ReadOnly))
            break;
        const QJsonObject json = QJsonDocument::fromJson(f.read(1 << 16)).object();
        QHash<QString, QString> record;
        for (const QString& name : {QStringLiteral("id"), QStringLiteral("version"), QStringLiteral("executable")}) {
            if (json.value(name).isString())
                record.insert(name, json.value(name).toString());
        }
        for (const QString& sub : {QStringLiteral("app"), QStringLiteral("bin")}) {
            const QString recorded = QDir(QDir(up).filePath(sub)).filePath(record.value(QStringLiteral("executable")));
            if (record.value(QStringLiteral("executable")).isEmpty() || pathKey(recorded) != pathKey(path))
                continue;
            const RunnerSpec* spec = findSpec(specs, record.value(QStringLiteral("id")));
            found.runnerId = detectable(spec) ? spec->id : QString();
            found.folder = up;
            found.home = up;
            found.program = detectable(spec) && pathKey(QDir(QDir(up).filePath(sub)).filePath(spec->executable)) == pathKey(path) ? clean(QDir(up).filePath(sub)) : QString();
            found.version = record.value(QStringLiteral("version"), QString::fromLatin1(Runners::kCustomVersion));
            found.pinned = spec && found.version.compare(spec->pinnedVersion(), Qt::CaseInsensitive) == 0;
            found.how = QStringLiteral("A runner folder of an earlier XSEmu copy (%1 %2)").arg(record.value(QStringLiteral("id")), found.version);
            found.saves = saveCount(found.dataDir());
            return found;
        }
        break;
    }

    QList<const RunnerSpec*> candidates;
    for (const RunnerSpec* s : specs) {
        if (detectable(s) && baseName(s->executable).compare(program.fileName(), Qt::CaseInsensitive) == 0)
            candidates << s;
    }
    if (candidates.isEmpty())
        return std::nullopt;
    const QString hash = sha256(path);
    const RunnerSpec* best = nullptr;
    int bestScore = -1;
    for (const RunnerSpec* s : candidates) {
        int score = 0;
        bool pinned = false;
        for (const auto& [file, sha] : s->fileSha256) {
            if (pathKey(file) == pathKey(s->executable) && sha.compare(hash, Qt::CaseInsensitive) == 0)
                pinned = true;
        }
        if (s->assetName.compare(program.fileName(), Qt::CaseInsensitive) == 0 && s->assetSha256.compare(hash, Qt::CaseInsensitive) == 0)
            pinned = true;
        if (pinned)
            score += 100;
        if (endsWithPath(path, s->executable))
            score += 2;
        if (marked(s->id, found.folder))
            score += 3;
        if (score > bestScore) {
            best = s;
            bestScore = score;
            found.pinned = pinned;
        }
    }
    found.runnerId = best->id;
    found.program = endsWithPath(path, best->executable) ? clean(path.left(path.size() - clean(best->executable).size() - 1)) : QString();
    found.version = found.pinned ? best->pinnedVersion() : QString::fromLatin1(Runners::kCustomVersion);
    found.how = found.pinned ? QStringLiteral("Its program is the catalog's %1 %2 (SHA-256)").arg(best->name, found.version)
              : bestScore >= 3 ? QStringLiteral("Its files are %1's; its program is not the pinned one").arg(best->name)
                               : QStringLiteral("Its program is named like %1's; its version is not the pinned one").arg(best->name);
    placeHome(found, places);
    found.saves = saveCount(found.dataDir());
    return found;
}

RunnerDetect::Result RunnerDetect::scan(const Places& places, const QList<const RunnerSpec*>& specs, const std::atomic_bool* cancel, int depth)
{
    Result r;
    QSet<QString> programs;
    for (const RunnerSpec* s : specs) {
        if (detectable(s))
            programs.insert(baseName(s->executable).toLower());
    }
    const QStringList& skip = places.skip;
    QSet<QString> seenInstalls, seenGames, seenSaves, visited;
    const auto stopped = [&] { return cancel && cancel->load(); };
    const auto walk = [&](const QString& root, int levels) {
        QList<QPair<QString, int>> stack{{clean(root), 0}};
        while (!stack.isEmpty()) {
            if (stopped()) {
                r.cancelled = true;
                return;
            }
            const auto [dir, level] = stack.takeLast();
            if (visited.contains(pathKey(dir)) || std::any_of(skip.cbegin(), skip.cend(), [&dir](const QString& s) { return inside(dir, s); }))
                continue;
            visited.insert(pathKey(dir));
            const QFileInfoList entries = QDir(dir).entryInfoList(QDir::Files | QDir::Dirs | QDir::NoDotAndDotDot, QDir::Name | QDir::DirsFirst);
            if (std::any_of(entries.cbegin(), entries.cend(), [](const QFileInfo& e) {
                    return e.isFile() && e.fileName().compare(QLatin1String("MicrosoftGame.config"), Qt::CaseInsensitive) == 0;
                })) {
                addGame(r, seenGames, dir); // a game's own folders are not searched further
                continue;
            }
            bool package = false;
            for (const QFileInfo& e : entries) {
                if (!e.isFile() || !programs.contains(e.fileName().toLower()))
                    continue;
                const auto found = identify(e.absoluteFilePath(), places, specs);
                if (!found)
                    continue;
                package = true;
                if (seenInstalls.contains(pathKey(found->folder)))
                    continue;
                seenInstalls.insert(pathKey(found->folder));
                if (found->runnerId.isEmpty()) {
                    addSaves(r, seenSaves, QStringLiteral("An earlier XSEmu runner folder, %1").arg(QDir::toNativeSeparators(found->folder)), found->dataDir());
                    continue;
                }
                r.installs << *found;
                for (const QString& configured : {configuredGame(found->folder), configuredGame(found->home)})
                    addGame(r, seenGames, configured);
            }
            if (package || level >= levels)
                continue;
            for (auto it = entries.crbegin(); it != entries.crend(); ++it) {
                if (it->isDir() && !it->isSymLink() && !it->isJunction() && !skippedName(it->fileName()))
                    stack.append({clean(it->absoluteFilePath()), level + 1});
            }
        }
    };
    for (const QString& root : places.shallow) {
        if (isDir(root))
            walk(root, depth);
    }
    for (const QString& root : places.drives) {
        if (isDir(root))
            walk(root, 2);
    }
    if (r.cancelled)
        return r;
    for (const Install& found : std::as_const(r.installs)) {
        const RunnerSpec* spec = findSpec(specs, found.runnerId);
        addSaves(r, seenSaves, QStringLiteral("%1 in %2").arg(spec ? spec->name : found.runnerId, QDir::toNativeSeparators(found.home)), found.dataDir());
    }
    // the homes standalone installs keep, even when the program itself is somewhere the scan did not go
    if (!places.appData.isEmpty())
        addSaves(r, seenSaves, QStringLiteral("larp (GIMZZY) in %1").arg(QDir::toNativeSeparators(QDir(places.appData).filePath(QStringLiteral("GimzzyLarp")))),
                 QDir(places.appData).filePath(QStringLiteral("GimzzyLarp/data")));
    if (!places.localAppData.isEmpty()) {
        for (const QString& folder : {QStringLiteral("victory"), QStringLiteral("darner")}) {
            const QString home = QDir(places.localAppData).filePath(folder);
            addSaves(r, seenSaves, QStringLiteral("A runner's saves in %1").arg(QDir::toNativeSeparators(home)), QDir(home).filePath(QStringLiteral("data")));
        }
    }
    // the same homes inside each Wine prefix, and larp's own Linux home
    for (const Places::Prefix& prefix : places.prefixes) {
        addSaves(r, seenSaves, QStringLiteral("larp (GIMZZY) in %1").arg(QDir(prefix.appData).filePath(QStringLiteral("GimzzyLarp"))),
                 QDir(prefix.appData).filePath(QStringLiteral("GimzzyLarp/data")));
        for (const QString& folder : {QStringLiteral("victory"), QStringLiteral("darner")}) {
            const QString home = QDir(prefix.localAppData).filePath(folder);
            addSaves(r, seenSaves, QStringLiteral("A runner's saves in %1").arg(home), QDir(home).filePath(QStringLiteral("data")));
        }
    }
    if (!places.larpLinuxHome.isEmpty())
        addSaves(r, seenSaves, QStringLiteral("larp's Linux saves in %1").arg(places.larpLinuxHome), QDir(places.larpLinuxHome).filePath(QStringLiteral("data")));
    return r;
}

qint64 RunnerDetect::treeBytes(const QString& dir, const QStringList& skip)
{
    qint64 bytes = 0;
    QDirIterator it(dir, QDir::Files | QDir::Hidden | QDir::System | QDir::NoDotAndDotDot, QDirIterator::Subdirectories);
    while (it.hasNext()) {
        it.next();
        const QString rel = QDir(dir).relativeFilePath(it.filePath());
        if (!skip.contains(rel.section(QLatin1Char('/'), 0, 0), Qt::CaseInsensitive) && !it.fileInfo().isSymLink())
            bytes += it.fileInfo().size();
    }
    return bytes;
}

bool RunnerDetect::copyTree(const QString& from, const QString& to, const QStringList& skip, const std::function<void(qint64, qint64)>& progress,
                            const std::atomic_bool* cancel, QString* error)
{
    const auto fail = [error](const QString& why) {
        if (error)
            *error = why;
        return false;
    };
    if (!isDir(from))
        return fail(QStringLiteral("%1 is not a folder any more.").arg(QDir::toNativeSeparators(from)));
    if (QFileInfo::exists(to))
        return fail(QStringLiteral("%1 is there already.").arg(QDir::toNativeSeparators(to)));
    struct File {
        QString rel;
        qint64 size;
    };
    QList<File> files;
    qint64 total = 0;
    QDirIterator it(from, QDir::Files | QDir::Hidden | QDir::System | QDir::NoDotAndDotDot, QDirIterator::Subdirectories);
    while (it.hasNext()) {
        it.next();
        const QString rel = QDir(from).relativeFilePath(it.filePath());
        if (skip.contains(rel.section(QLatin1Char('/'), 0, 0), Qt::CaseInsensitive) || it.fileInfo().isSymLink())
            continue;
        files.append({rel, it.fileInfo().size()});
        total += it.fileInfo().size();
    }
    const QString staging = to + QStringLiteral(".part");
    QDir(staging).removeRecursively();
    if (!QDir().mkpath(staging))
        return fail(QStringLiteral("Could not create %1.").arg(QDir::toNativeSeparators(staging)));
    qint64 done = 0;
    for (const File& f : std::as_const(files)) {
        if (cancel && cancel->load()) {
            QDir(staging).removeRecursively();
            return fail(QStringLiteral("Stopped."));
        }
        const QString dst = QDir(staging).filePath(f.rel);
        if (!QDir().mkpath(QFileInfo(dst).absolutePath()) || !QFile::copy(QDir(from).filePath(f.rel), dst) || QFileInfo(dst).size() != f.size) {
            QDir(staging).removeRecursively();
            return fail(QStringLiteral("Could not copy %1.").arg(QDir::toNativeSeparators(QDir(from).filePath(f.rel))));
        }
        done += f.size;
        if (progress)
            progress(done, total);
    }
    if (treeBytes(staging) != total || !QDir().rename(staging, to)) {
        QDir(staging).removeRecursively();
        return fail(QStringLiteral("The copy in %1 did not check out.").arg(QDir::toNativeSeparators(to)));
    }
    return true;
}

RunnerDetect::InstallScan::InstallScan(QObject* parent)
    : QObject(parent)
{
}

RunnerDetect::InstallScan::~InstallScan() { cancel(); }

void RunnerDetect::InstallScan::start(Places places, const QList<const RunnerSpec*>& specs, int depth)
{
    cancel();
    QList<RunnerSpec> copies;
    for (const RunnerSpec* s : specs) {
        if (!s)
            continue;
        copies << *s;
        if (!s->shipsWithLauncher())
            places.skip << Paths::runnerDir(s->id); // what the launcher keeps is not "found"
    }
    m_cancel = std::make_shared<std::atomic_bool>(false);
    m_running = true;
    const quint64 generation = ++m_generation;
    emit started();
    const QPointer<InstallScan> self = this;
    QThreadPool::globalInstance()->start([self, places, copies, depth, generation, stop = m_cancel] {
        QList<const RunnerSpec*> pointers;
        for (const RunnerSpec& s : copies)
            pointers << &s;
        Result result = scan(places, pointers, stop.get(), depth);
        QMetaObject::invokeMethod(qApp, [self, generation, result = std::move(result)] {
            if (!self || self->m_generation != generation)
                return;
            self->m_running = false;
            self->m_result = result;
            emit self->finished();
        });
    });
}

void RunnerDetect::InstallScan::cancel()
{
    if (m_cancel)
        m_cancel->store(true);
    if (m_running) {
        ++m_generation;
        m_running = false;
        m_result = Result{};
        m_result.cancelled = true;
        emit finished();
    }
}

void RunnerDetect::InstallScan::setResult(const Result& result)
{
    if (m_cancel)
        m_cancel->store(true);
    ++m_generation;
    m_running = false;
    m_result = result;
    emit finished();
}
