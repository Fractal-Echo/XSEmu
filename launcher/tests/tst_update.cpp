// The update service against a fake release: the version rules, the manifest parse (a launcher-only
// manifest, and an older one whose "core" entry is ignored), and a launcher update up to the point
// where its updater script would start (download, SHA-256, the unpacked launcher). Fixtures use
// injected metadata and loopback HTTP rather than GitHub.

#include "core/AppSettings.h"
#include "core/ProcessGate.h"
#include "core/Release.h"
#include "core/UpdateService.h"

#include <QCryptographicHash>
#include <QHash>
#include <QDir>
#include <QElapsedTimer>
#include <QFile>
#include <QFileInfo>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QTcpServer>
#include <QTcpSocket>
#include <QTemporaryDir>
#include <QTest>
#include <QVersionNumber>

#include <cstdio>
#include <cstdlib>
#include <atomic>
#include <chrono>
#include <functional>
#include <thread>

namespace {

quint32 crc32(const QByteArray& data)
{
    static quint32 table[256];
    static bool built = false;
    if (!built) {
        for (quint32 i = 0; i < 256; ++i) {
            quint32 c = i;
            for (int k = 0; k < 8; ++k)
                c = (c & 1) ? 0xEDB88320u ^ (c >> 1) : c >> 1;
            table[i] = c;
        }
        built = true;
    }
    quint32 c = 0xFFFFFFFFu;
    for (char b : data)
        c = table[(c ^ quint8(b)) & 0xFF] ^ (c >> 8);
    return c ^ 0xFFFFFFFFu;
}

void put16(QByteArray& out, quint16 v) { out.append(char(v & 0xFF)); out.append(char(v >> 8)); }
void put32(QByteArray& out, quint32 v)
{
    for (int i = 0; i < 4; ++i)
        out.append(char((v >> (8 * i)) & 0xFF));
}

// A stored (uncompressed) zip, which tar, unzip and Expand-Archive all read, so the test needs no zip
// tool of its own.
bool writeZip(const QString& path, const QList<QPair<QString, QByteArray>>& entries)
{
    QByteArray local, central;
    for (const auto& [name, bytes] : entries) {
        const QByteArray n = name.toUtf8();
        const quint32 crc = crc32(bytes);
        const quint32 offset = quint32(local.size());
        put32(local, 0x04034b50);
        put16(local, 20);
        put16(local, 0);
        put16(local, 0); // stored
        put32(local, 0); // time/date
        put32(local, crc);
        put32(local, quint32(bytes.size()));
        put32(local, quint32(bytes.size()));
        put16(local, quint16(n.size()));
        put16(local, 0);
        local.append(n);
        local.append(bytes);

        put32(central, 0x02014b50);
        put16(central, 0x031E); // made by unix
        put16(central, 20);
        put16(central, 0);
        put16(central, 0);
        put32(central, 0);
        put32(central, crc);
        put32(central, quint32(bytes.size()));
        put32(central, quint32(bytes.size()));
        put16(central, quint16(n.size()));
        put16(central, 0);
        put16(central, 0);
        put16(central, 0);
        put16(central, 0);
        put32(central, 0100755u << 16);
        put32(central, offset);
        central.append(n);
    }
    QByteArray eocd;
    put32(eocd, 0x06054b50);
    put16(eocd, 0);
    put16(eocd, 0);
    put16(eocd, quint16(entries.size()));
    put16(eocd, quint16(entries.size()));
    put32(eocd, quint32(central.size()));
    put32(eocd, quint32(local.size()));
    put16(eocd, 0);

    QFile f(path);
    if (!f.open(QIODevice::WriteOnly))
        return false;
    f.write(local);
    f.write(central);
    f.write(eocd);
    return true;
}

QByteArray bytesOf(const QString& path)
{
    QFile f(path);
    return f.open(QIODevice::ReadOnly) ? f.readAll() : QByteArray();
}

QString shaOf(const QByteArray& bytes)
{
    return QString::fromLatin1(QCryptographicHash::hash(bytes, QCryptographicHash::Sha256).toHex());
}

QJsonObject releaseJson(const QString& tag, bool prerelease, const QStringList& assets)
{
    QJsonArray list;
    for (const QString& name : assets) {
        list.append(QJsonObject{{QStringLiteral("name"), name},
                                {QStringLiteral("browser_download_url"), QStringLiteral("https://example.invalid/%1/%2").arg(tag, name)},
                                {QStringLiteral("digest"), QString()}});
    }
    return QJsonObject{{QStringLiteral("tag_name"), tag},
                       {QStringLiteral("prerelease"), prerelease},
                       {QStringLiteral("draft"), false},
                       {QStringLiteral("published_at"), QStringLiteral("2026-11-27T09:00:00Z")},
                       {QStringLiteral("assets"), list}};
}

QJsonObject partJson(const QString& version, const QString& asset, const QString& sha, qint64 size)
{
    return QJsonObject{{QStringLiteral("version"), version},
                       {QStringLiteral("asset"), asset},
                       {QStringLiteral("sha256"), sha},
                       {QStringLiteral("size"), double(size)}};
}

// What scripts/package_release.py writes: the launcher's entry only. A release from before the
// launcher-only ones also carries a "core" entry, which the launcher ignores.
QJsonObject manifestJson(const QString& tag, const QJsonObject& launcher, const QJsonObject& core = {})
{
    QJsonObject o{{QStringLiteral("schema"), 1},
                  {QStringLiteral("tag"), tag},
                  {QStringLiteral("version"), tag.mid(1)}};
    if (!launcher.isEmpty())
        o.insert(QStringLiteral("launcher"), launcher);
    if (!core.isEmpty())
        o.insert(QStringLiteral("core"), core);
    return o;
}

// A release newer than the launcher under test, whatever version it was built with.
QString nextReleaseVersion()
{
    const QVersionNumber installed = qMax(QVersionNumber(0, 1, 0), QVersionNumber::fromString(QStringLiteral(XSEMU_VERSION)));
    return QStringLiteral("%1.%2.%3-pre.1").arg(installed.majorVersion()).arg(installed.minorVersion()).arg(installed.microVersion() + 1);
}

const QString kLauncherAsset = QStringLiteral("XSEmuLauncher-windows.zip");
const QString kLauncherProgram = QStringLiteral("XSEmuLauncher/bin/XSEmuLauncher.exe");

// Progress of the run, in milliseconds: a test starting or waitFor still waiting moves it, and the
// watchdog at the end of this file gives up only when it stops moving.
static std::atomic<long long> g_progress{0};

static long long nowMs()
{
    return std::chrono::duration_cast<std::chrono::milliseconds>(std::chrono::steady_clock::now().time_since_epoch()).count();
}

static void noteProgress() { g_progress.store(nowMs()); }

bool waitFor(const std::function<bool()>& done, int timeoutMs = 30000)
{
    QElapsedTimer clock;
    clock.start();
    while (clock.elapsed() < timeoutMs) {
        noteProgress();
        QCoreApplication::processEvents(QEventLoop::AllEvents, 20);
        if (done())
            return true;
        QTest::qWait(10);
    }
    return done();
}

// One launcher folder: <tmp>/launcher, with an old install's core/ beside the launcher's files.
struct Fixture {
    QTemporaryDir tmp;
    QString appDir;
    QString appSettingsIni;

    Fixture()
    {
        appDir = tmp.filePath(QStringLiteral("launcher"));
        QDir().mkpath(QDir(appDir).filePath(QStringLiteral("core")));
        appSettingsIni = tmp.filePath(QStringLiteral("settings.ini"));
    }
};

// What the launcher hands its updater script: the arguments, and whether it was asked at all. The
// worker thread writes it before it posts the result the test waits for.
struct Updater {
    bool started = false;
    QStringList arguments;

    QString argument(const QString& name) const { return arguments.value(arguments.indexOf(name) + 1); }
    void attach(UpdateService& updates)
    {
        updates.setUpdaterStart([this](const QStringList& args) {
            arguments = args;
            started = true;
            return true;
        });
    }
};

// A pre-release newer than the launcher under test, served from local files: the launcher's
// archive and a manifest naming it.
class Fake {
public:
    struct Options {
        QList<QPair<QString, QByteArray>> entries; // the launcher archive; empty: a launcher program
        QString shaOverride;                       // the manifest names this hash instead
        bool legacyCoreEntry = false;              // the manifest also has a "core" entry
    };

    explicit Fake(Fixture& f) : Fake(f, Options()) {}
    Fake(Fixture& f, const Options& options)
        : version(nextReleaseVersion())
        , m_dir(f.tmp.filePath(QStringLiteral("release")))
    {
        QDir().mkpath(m_dir);
        const QString manifestAsset = QStringLiteral("xsemu-manifest.json");
        const QString coreAsset = QStringLiteral("XSEmuCore-windows.zip");
        const QString launcherZip = QDir(m_dir).filePath(kLauncherAsset);
        writeZip(launcherZip, options.entries.isEmpty() ? QList<QPair<QString, QByteArray>>{{kLauncherProgram, QByteArray("the new launcher")}}
                                                        : options.entries);
        const QByteArray launcherBytes = bytesOf(launcherZip);
        const QString launcherSha = options.shaOverride.isEmpty() ? shaOf(launcherBytes) : options.shaOverride;

        const QString tag = QStringLiteral("v") + version;
        QStringList assets{kLauncherAsset, manifestAsset};
        if (options.legacyCoreEntry)
            assets << coreAsset;
        const QJsonObject release = releaseJson(tag, true, assets);
        const QJsonObject manifest = manifestJson(
            tag, partJson(version, kLauncherAsset, launcherSha, launcherBytes.size()),
            options.legacyCoreEntry ? partJson(version, coreAsset, QString(64, QLatin1Char('b')), 20) : QJsonObject{});

        bodies.insert(QString::fromLatin1(UpdateService::kApiReleases), QJsonDocument(QJsonArray{release}).toJson());
        bodies.insert(releaseAssetUrl(release, manifestAsset), QJsonDocument(manifest).toJson());
        downloads.insert(releaseAssetUrl(release, kLauncherAsset), launcherZip);
    }

    void attach(UpdateService& updates)
    {
        updates.setTransport(
            [this](const QUrl& url, QString* error, int) -> QByteArray {
                if (!bodies.contains(url.toString())) {
                    if (error)
                        *error = QStringLiteral("no fixture for %1").arg(url.toString());
                    return {};
                }
                return bodies.value(url.toString());
            },
            [this](const QUrl& url, const QString& file, const std::function<bool(qint64, qint64)>& progress, QString* error) {
                const QString from = downloads.value(url.toString());
                if (from.isEmpty() || !QFile::exists(from)) {
                    if (error)
                        *error = QStringLiteral("no download for %1").arg(url.toString());
                    return false;
                }
                if (progress && !progress(0, 1))
                    return false;
                QFile::remove(file);
                const bool ok = QFile::copy(from, file);
                if (!ok && error)
                    *error = QStringLiteral("cannot copy the fixture");
                return ok;
            });
    }

    const QString version;

private:
    QString m_dir;
    QHash<QString, QByteArray> bodies;
    QHash<QString, QString> downloads;
};

}

class TestUpdate : public QObject {
    Q_OBJECT

private slots:
    void init() { noteProgress(); }

    void versions_data()
    {
        QTest::addColumn<QString>("candidate");
        QTest::addColumn<QString>("installed");
        QTest::addColumn<bool>("newer");
        QTest::newRow("patch") << "0.1.1" << "0.1.0" << true;
        QTest::newRow("same") << "0.1.0" << "0.1.0" << false;
        QTest::newRow("older") << "0.0.9" << "0.1.0" << false;
        QTest::newRow("tag prefix") << "v0.2.0" << "0.1.0" << true;
        QTest::newRow("same stable release") << "v0.2.0" << "0.2.0" << false;
        QTest::newRow("stable after matching pre-release") << "v0.2.0" << "0.2.0-pre.1" << true;
        QTest::newRow("truncated installed build") << "0.2.0" << "0" << false;
        QTest::newRow("truncated candidate") << "0" << "0.2.0" << false;
        QTest::newRow("incomplete installed build") << "0.2.1" << "0.2" << false;
        QTest::newRow("pre after pre") << "0.1.0-pre.2" << "0.1.0-pre.1" << true;
        QTest::newRow("same pre") << "0.1.0-pre.1" << "0.1.0-pre.1" << false;
        QTest::newRow("release beats its pre") << "0.1.1" << "0.1.1-pre.1" << true;
        // A finished release is not replaced by a pre-release of the same version, whatever the
        // installed build reports: the next release has to be tagged above it (v0.1.1-pre.1).
        QTest::newRow("pre of a finished version") << "0.1.0-pre.2" << "0.1.0" << false;
        QTest::newRow("next family pre") << "0.1.1-pre.1" << "0.1.0" << true;
        QTest::newRow("unparseable installed") << "0.1.0" << "" << false;
        QTest::newRow("numbers past ten") << "0.1.10" << "0.1.9" << true;
    }

    void versions()
    {
        QFETCH(QString, candidate);
        QFETCH(QString, installed);
        QFETCH(bool, newer);
        QCOMPARE(newerThan(candidate, installed), newer);
    }

    void manifestParses()
    {
        const QJsonObject release = releaseJson(QStringLiteral("v0.1.1-pre.1"), true,
                                                {kLauncherAsset, QStringLiteral("xsemu-manifest.json")});
        const QJsonObject manifest = manifestJson(
            QStringLiteral("v0.1.1-pre.1"), partJson(QStringLiteral("0.1.1-pre.1"), kLauncherAsset, QString(64, QLatin1Char('a')), 10));
        QString why;
        const ReleaseInfo info = parseRelease(release, manifest, &why);
        QVERIFY2(info.hasParts(), qPrintable(why));
        QCOMPARE(info.version, QStringLiteral("0.1.1-pre.1"));
        QVERIFY(info.prerelease);
        QVERIFY(info.launcher.valid());
        QCOMPARE(info.launcher.version, QStringLiteral("0.1.1-pre.1"));
        QCOMPARE(info.launcher.url, QStringLiteral("https://example.invalid/v0.1.1-pre.1/XSEmuLauncher-windows.zip"));
        QCOMPARE(info.launcher.size, qint64(10));

        // An asset the release does not carry is a broken manifest, not an update.
        QJsonObject wrongAsset = manifest;
        wrongAsset.insert(QStringLiteral("launcher"),
                          partJson(QStringLiteral("0.1.1-pre.1"), QStringLiteral("missing.zip"), QString(64, QLatin1Char('a')), 10));
        QVERIFY(!parseRelease(release, wrongAsset, &why).hasParts());
        QVERIFY(why.contains(QStringLiteral("missing.zip")));

        // A manifest for another tag is not this release's.
        QJsonObject otherTag = manifest;
        otherTag.insert(QStringLiteral("tag"), QStringLiteral("v0.1.0-pre.3"));
        QVERIFY(!parseRelease(release, otherTag, &why).hasParts());
        QVERIFY(why.contains(QStringLiteral("v0.1.0-pre.3")));
    }

    void aManifestWithACoreEntryIsParsedWithoutIt()
    {
        // A release from before the launcher-only ones: the manifest still names the Core's archive.
        const QString tag = QStringLiteral("v0.1.1-pre.1");
        const QJsonObject release = releaseJson(tag, true,
                                                {kLauncherAsset, QStringLiteral("XSEmuCore-windows.zip"), QStringLiteral("xsemu-manifest.json")});
        const QJsonObject launcher = partJson(QStringLiteral("0.1.1-pre.1"), kLauncherAsset, QString(64, QLatin1Char('a')), 10);
        QJsonObject core = partJson(QStringLiteral("0.1.1-pre.1"), QStringLiteral("XSEmuCore-windows.zip"), QString(64, QLatin1Char('b')), 20);
        core.insert(QStringLiteral("files"), QJsonObject{{QStringLiteral("XSEmu.exe"), QString(64, QLatin1Char('c'))}});
        QString why;
        const ReleaseInfo info = parseRelease(release, manifestJson(tag, launcher, core), &why);
        QVERIFY2(info.hasParts(), qPrintable(why));
        QVERIFY(why.isEmpty());
        QVERIFY(info.launcher.valid());
        QCOMPARE(info.launcher.asset, kLauncherAsset);

        // Not even a broken Core entry (its asset missing from the release) stands in the way.
        const QJsonObject brokenCore = partJson(QStringLiteral("0.1.1-pre.1"), QStringLiteral("missing.zip"), QString(64, QLatin1Char('b')), 20);
        QVERIFY(parseRelease(release, manifestJson(tag, launcher, brokenCore), &why).launcher.valid());
        QVERIFY2(why.isEmpty(), qPrintable(why));

        // A manifest with nothing but a Core entry offers nothing.
        QVERIFY(!parseRelease(release, manifestJson(tag, {}, core), &why).hasParts());
    }

    void aLauncherOnlyManifestOffersTheLauncherUpdate()
    {
        Fixture f;
        Fake fake(f);
        AppSettings settings(f.appSettingsIni);
        settings.setPrereleaseUpdates(true);
        ProcessGate gate;
        UpdateService updates(settings, gate);
        updates.setReleasedBuild(true); // a build made for a tag: the launcher updates itself
        updates.setAppDir(f.appDir);
        fake.attach(updates);

        updates.check(true);
        QVERIFY(waitFor([&] { return !updates.status().busy(); }));
        const UpdateService::Status st = updates.status();
        QCOMPARE(st.state, UpdateService::State::Available);
        QVERIFY2(st.launcherUpdate, qPrintable(st.message));
        QVERIFY(st.updateAvailable());
        QCOMPARE(st.release.launcher.version, fake.version);
        QCOMPARE(st.message, QStringLiteral("XSEmu Launcher %1 is available.").arg(fake.version));
        QVERIFY(!settings.lastUpdateCheck().isNull());
    }

    void aReleaseWithACoreEntryStillOffersTheLauncher()
    {
        Fixture f;
        Fake::Options withCore;
        withCore.legacyCoreEntry = true;
        Fake fake(f, withCore);
        AppSettings settings(f.appSettingsIni);
        settings.setPrereleaseUpdates(true);
        ProcessGate gate;
        UpdateService updates(settings, gate);
        updates.setReleasedBuild(true);
        updates.setAppDir(f.appDir);
        fake.attach(updates);

        updates.check(true);
        QVERIFY(waitFor([&] { return !updates.status().busy(); }));
        const UpdateService::Status st = updates.status();
        QCOMPARE(st.state, UpdateService::State::Available);
        QVERIFY2(st.launcherUpdate, qPrintable(st.message));
        QVERIFY2(!st.message.contains(QStringLiteral("Core")), qPrintable(st.message));
    }

    void aBuildFromSourceDoesNotOfferAReleaseOfItself()
    {
        Fixture f;
        Fake fake(f);
        AppSettings settings(f.appSettingsIni);
        settings.setPrereleaseUpdates(true);
        ProcessGate gate;
        UpdateService updates(settings, gate);
        updates.setReleasedBuild(false); // the CI launcher, or one built here: no tag carries its version
        updates.setAppDir(f.appDir);
        fake.attach(updates);

        updates.check(true);
        QVERIFY(waitFor([&] { return !updates.status().busy(); }));
        const UpdateService::Status st = updates.status();
        QVERIFY2(!st.launcherUpdate, qPrintable(st.message));
        QCOMPARE(st.state, UpdateService::State::UpToDate);
        QVERIFY2(st.message.contains(QStringLiteral("built from source")), qPrintable(st.message));
        QVERIFY2(st.message.contains(updates.launcherVersion()), qPrintable(st.message));
    }

    void checkIgnoresPrereleasesWhenOff()
    {
        Fixture f;
        Fake fake(f);
        AppSettings settings(f.appSettingsIni);
        settings.setPrereleaseUpdates(false);
        ProcessGate gate;
        UpdateService updates(settings, gate);
        updates.setReleasedBuild(true);
        updates.setAppDir(f.appDir);
        fake.attach(updates);

        updates.check(true);
        QVERIFY(waitFor([&] { return !updates.status().busy(); }));
        QCOMPARE(updates.status().state, UpdateService::State::UpToDate);
        QVERIFY(!updates.status().updateAvailable());
    }

    void sameReleaseOffersNoUpdate()
    {
        Fixture f;
        AppSettings settings(f.appSettingsIni);
        settings.setPrereleaseUpdates(true);
        ProcessGate gate;
        UpdateService updates(settings, gate);
        updates.setReleasedBuild(true);
        updates.setAppDir(f.appDir);
        const QString version = updates.launcherVersion();

        const QString tag = QStringLiteral("v") + version;
        const QJsonObject release = releaseJson(tag, version.contains(QLatin1Char('-')),
                                                {QStringLiteral("xsemu-manifest.json"), kLauncherAsset});
        const QByteArray releases = QJsonDocument(QJsonArray{release}).toJson();
        updates.setTransport([releases](const QUrl& url, QString* error, int) {
            if (url.toString() == QLatin1String(UpdateService::kApiReleases))
                return releases;
            *error = QStringLiteral("the installed release should not need a manifest fetch");
            return QByteArray();
        }, {});
        updates.check(true);
        QVERIFY(waitFor([&] { return !updates.status().busy(); }));
        const auto st = updates.status();
        QCOMPARE(st.state, UpdateService::State::UpToDate);
        QCOMPARE(st.launcherVersion, version);
        QVERIFY(!st.launcherUpdate);
        QVERIFY(!st.updateAvailable());
        QCOMPARE(st.message, QStringLiteral("No newer release than %1 was found.").arg(version));
    }

    void downloadsLargeRedirectedAsset_data()
    {
        QTest::addColumn<int>("status");
        QTest::addColumn<bool>("shortBody");
        QTest::addColumn<bool>("recover");
        QTest::addColumn<QString>("expectedError");
        QTest::newRow("full") << 200 << false << false << QString();
        QTest::newRow("partial-then-full") << 206 << true << true << QString();
        QTest::newRow("persistent-partial") << 206 << true << false << QStringLiteral("HTTP 206");
        QTest::newRow("short-success") << 200 << true << false << QStringLiteral("expected");
    }

    void downloadsLargeRedirectedAsset()
    {
        QFETCH(int, status);
        QFETCH(bool, shortBody);
        QFETCH(bool, recover);
        QFETCH(QString, expectedError);

        Fixture f;
        const QString version = nextReleaseVersion();
        const QString tag = QStringLiteral("v") + version;
        const QString asset = kLauncherAsset;
        const QString zip = f.tmp.filePath(asset);
        QVERIFY(writeZip(zip, {{kLauncherProgram, QByteArray("the new launcher")},
                               {QStringLiteral("XSEmuLauncher/bin/padding.bin"), QByteArray(60 * 1024 * 1024, 'a')}}));
        const qint64 fullSize = QFileInfo(zip).size();
        const QString hash = fileSha256(zip);
        QVERIFY(!hash.isEmpty());
        QTcpServer server;
        QVERIFY(server.listen(QHostAddress::LocalHost));
        QStringList requests;
        bool retriedWithoutCache = false;
        connect(&server, &QTcpServer::newConnection, &server, [&] {
            while (auto* socket = server.nextPendingConnection()) {
                connect(socket, &QTcpSocket::disconnected, socket, &QObject::deleteLater);
                connect(socket, &QTcpSocket::readyRead, socket, [&, socket, request = QByteArray()]() mutable {
                    request += socket->readAll();
                    if (!request.contains("\r\n\r\n"))
                        return;
                    const QString path = QString::fromLatin1(request.split(' ').value(1));
                    requests.append(path);
                    if (path == QLatin1String("/release.zip")) {
                        if (requests.size() == 3)
                            retriedWithoutCache = request.toLower().contains("\r\ncache-control: no-cache\r\n");
                        socket->write("HTTP/1.1 302 Found\r\nLocation: /storage.zip\r\nContent-Length: 8\r\nConnection: close\r\n\r\nredirect");
                    } else if (path == QLatin1String("/storage.zip")) {
                        QFile payload(zip);
                        if (!payload.open(QIODevice::ReadOnly)) {
                            socket->abort();
                            return;
                        }
                        const bool full = recover && requests.size() == 4;
                        const int responseStatus = full ? 200 : status;
                        const qint64 responseSize = shortBody && !full ? 1024 * 1024 : fullSize;
                        QByteArray headers = "HTTP/1.1 " + QByteArray::number(responseStatus) + " Asset\r\nConnection: close\r\n"
                                             "Content-Type: application/octet-stream\r\nContent-Length: "
                                             + QByteArray::number(responseSize) + "\r\n";
                        if (responseStatus == 206)
                            headers += "Content-Range: bytes 0-" + QByteArray::number(responseSize - 1) + '/' + QByteArray::number(fullSize) + "\r\n";
                        socket->write(headers + "\r\n");
                        socket->write(payload.read(responseSize));
                    }
                    socket->disconnectFromHost();
                });
            }
        });
        const QString manifestName = QStringLiteral("xsemu-manifest.json");
        const QString manifestUrl = QStringLiteral("https://example.invalid/%1/%2").arg(tag, manifestName);
        QJsonObject release = releaseJson(tag, false, {asset, manifestName});
        QJsonArray assets = release.value(QStringLiteral("assets")).toArray();
        QJsonObject launcherAsset = assets.first().toObject();
        launcherAsset.insert(QStringLiteral("browser_download_url"), QStringLiteral("http://127.0.0.1:%1/release.zip").arg(server.serverPort()));
        assets.replace(0, launcherAsset);
        release.insert(QStringLiteral("assets"), assets);
        const QByteArray manifest = QJsonDocument(manifestJson(tag, partJson(version, asset, hash, fullSize))).toJson();
        const QByteArray releases = QJsonDocument(QJsonArray{release}).toJson();

        AppSettings settings(f.appSettingsIni);
        settings.setPrereleaseUpdates(true);
        ProcessGate gate;
        UpdateService updates(settings, gate);
        updates.setReleasedBuild(true);
        updates.setAppDir(f.appDir);
        updates.setTransport([&](const QUrl& url, QString* error, int) {
            if (url.toString() == QLatin1String(UpdateService::kApiReleases))
                return releases;
            if (url.toString() == manifestUrl)
                return manifest;
            *error = QStringLiteral("unexpected metadata URL");
            return QByteArray();
        }, {});
        Updater updater;
        updater.attach(updates);
        bool ready = false;
        connect(&updates, &UpdateService::launcherUpdateReady, this, [&ready] { ready = true; });
        updates.check(true);
        QVERIFY(waitFor([&] { return !updates.status().busy(); }));
        QCOMPARE(updates.status().state, UpdateService::State::Available);
        updates.install();
        QVERIFY(waitFor([&] { return ready || updates.status().state == UpdateService::State::Failed; }, 60000));
        const QStringList downloadPath{QStringLiteral("/release.zip"), QStringLiteral("/storage.zip")};
        QCOMPARE(requests, status == 206 ? downloadPath + downloadPath : downloadPath);
        QCOMPARE(retriedWithoutCache, status == 206);
        const auto result = updates.status();
        if (expectedError.isEmpty()) {
            QCOMPARE(result.error, QString());
            QVERIFY(ready);
            QVERIFY(updater.started);
            QVERIFY(gate.isFree());
            const QString stage = updater.argument(QStringLiteral("-Stage"));
            QCOMPARE(bytesOf(QDir(stage).filePath(QStringLiteral("XSEmuLauncher.exe"))), QByteArray("the new launcher"));
            QCOMPARE(QDir::cleanPath(updater.argument(QStringLiteral("-AppDir"))), QDir::cleanPath(f.appDir));
            QCOMPARE(updater.argument(QStringLiteral("-Program")), QStringLiteral("XSEmuLauncher.exe"));
        } else {
            QCOMPARE(result.state, UpdateService::State::Failed);
            QVERIFY2(result.error.contains(expectedError), qPrintable(result.error));
            QVERIFY(!ready);
            QVERIFY(!updater.started);
        }
    }

    void aBadChecksumInstallsNothing()
    {
        Fixture f;
        // The manifest names another hash than the asset the release serves.
        Fake::Options wrongHash;
        wrongHash.shaOverride = QString(64, QLatin1Char('0'));
        Fake fake(f, wrongHash);
        AppSettings settings(f.appSettingsIni);
        settings.setPrereleaseUpdates(true);
        ProcessGate gate;
        UpdateService updates(settings, gate);
        updates.setReleasedBuild(true);
        updates.setAppDir(f.appDir);
        fake.attach(updates);
        Updater updater;
        updater.attach(updates);

        updates.check(true);
        QVERIFY(waitFor([&] { return !updates.status().busy(); }));
        updates.install();
        QVERIFY(waitFor([&] { return !updates.status().busy(); }));
        QCOMPARE(updates.status().state, UpdateService::State::Failed);
        QVERIFY(updates.status().error.contains(QStringLiteral("SHA-256")));
        QVERIFY(!updater.started);
        QVERIFY(gate.isFree());
    }

    void aZipWithoutTheLauncherIsNotInstalled()
    {
        Fixture f;
        Fake::Options noLauncher;
        noLauncher.entries = {{QStringLiteral("XSEmuLauncher/bin/Qt6Core.dll"), QByteArray("qt")}};
        Fake fake(f, noLauncher);
        AppSettings settings(f.appSettingsIni);
        settings.setPrereleaseUpdates(true);
        ProcessGate gate;
        UpdateService updates(settings, gate);
        updates.setReleasedBuild(true);
        updates.setAppDir(f.appDir);
        fake.attach(updates);
        Updater updater;
        updater.attach(updates);

        updates.check(true);
        QVERIFY(waitFor([&] { return !updates.status().busy(); }));
        updates.install();
        QVERIFY2(waitFor([&] { return !updates.status().busy(); }, 60000), qPrintable(updates.status().message));
        QCOMPARE(updates.status().state, UpdateService::State::Failed);
        QVERIFY2(updates.status().error.contains(QStringLiteral("XSEmuLauncher.exe")), qPrintable(updates.status().error));
        QVERIFY(!updater.started);
    }

    void aRunningGameBlocksInstalling()
    {
        Fixture f;
        Fake fake(f);
        AppSettings settings(f.appSettingsIni);
        settings.setPrereleaseUpdates(true);
        ProcessGate gate;
        UpdateService updates(settings, gate);
        updates.setReleasedBuild(true);
        updates.setAppDir(f.appDir);
        fake.attach(updates);
        Updater updater;
        updater.attach(updates);

        updates.check(true);
        QVERIFY(waitFor([&] { return !updates.status().busy(); }));
        QVERIFY(updates.status().launcherUpdate);
        QVERIFY(gate.acquire(ProcessGate::Owner::Game, QStringLiteral("A game"), [] {}));
        QString why;
        QVERIFY(!updates.canInstall(&why));
        QVERIFY2(why.contains(QStringLiteral("Stop it")), qPrintable(why));
        gate.release(ProcessGate::Owner::Game);
        QVERIFY2(updates.canInstall(&why), qPrintable(why));
    }

    void testLeverInstallsTheLauncher()
    {
        Fixture f;
        Fake fake(f);
        AppSettings settings(f.appSettingsIni);
        settings.setPrereleaseUpdates(true);
        ProcessGate gate;
        UpdateService updates(settings, gate);
        updates.setReleasedBuild(true); // the lever's whole point is a launcher that replaces itself
        updates.setAppDir(f.appDir);
        fake.attach(updates);
        Updater updater;
        updater.attach(updates);
        bool ready = false;
        connect(&updates, &UpdateService::launcherUpdateReady, this, [&ready] { ready = true; });

        updates.armTestLever(QStringLiteral("install"));
        updates.check(true);

        // The lever asks to replace the launcher with nobody clicking, up to its updater script.
        QVERIFY(waitFor([&] { return ready || updates.status().state == UpdateService::State::Failed; }));
        QVERIFY2(ready, qPrintable(updates.status().error));
        QVERIFY(updater.started);

        const QString text = leverLog(f);
        QVERIFY2(text.contains(QStringLiteral("armed 'install'")), qPrintable(text));
        QVERIFY2(text.contains(QStringLiteral("install: the launcher, %1 to %2").arg(updates.launcherVersion(), fake.version)), qPrintable(text));
    }

    void testLeverStopsAfterAFailedStep()
    {
        Fixture f;
        Fake::Options wrongHash;
        wrongHash.shaOverride = QString(64, QLatin1Char('0'));
        Fake fake(f, wrongHash);
        AppSettings settings(f.appSettingsIni);
        settings.setPrereleaseUpdates(true);
        ProcessGate gate;
        UpdateService updates(settings, gate);
        updates.setReleasedBuild(true);
        updates.setAppDir(f.appDir);
        fake.attach(updates);
        Updater updater;
        updater.attach(updates);

        updates.armTestLever(QStringLiteral("install"));
        updates.check(true);
        QVERIFY(waitFor([&] { return updates.status().state == UpdateService::State::Failed; }));
        QVERIFY2(updates.status().error.contains(QStringLiteral("SHA-256")), qPrintable(updates.status().error));

        // A later check must not pick the sequence back up.
        QTest::qWait(500);
        updates.check(true);
        QVERIFY(waitFor([&] { return !updates.status().busy(); }));
        QTest::qWait(500);
        QCOMPARE(updates.status().state, UpdateService::State::Available);
        const QString text = leverLog(f);
        QCOMPARE(text.count(QStringLiteral("install: the launcher")), 1);
        QVERIFY2(text.contains(QStringLiteral("stopped after a failed step")), qPrintable(text));
        QVERIFY(!updater.started);
    }

    void testLeverIgnoresAnyOtherValue()
    {
        Fixture f;
        Fake fake(f);
        AppSettings settings(f.appSettingsIni);
        settings.setPrereleaseUpdates(true);
        ProcessGate gate;
        UpdateService updates(settings, gate);
        updates.setReleasedBuild(true);
        updates.setAppDir(f.appDir);
        fake.attach(updates);
        Updater updater;
        updater.attach(updates);

        for (const QString& lever : {QStringLiteral("bogus"), QStringLiteral("restore")})
            updates.armTestLever(lever);
        updates.check(true);
        QVERIFY(waitFor([&] { return !updates.status().busy(); }));
        QTest::qWait(200);
        QCOMPARE(updates.status().state, UpdateService::State::Available);
        QVERIFY(!updater.started);
        const QString text = leverLog(f);
        QVERIFY2(text.contains(QStringLiteral("'bogus' is not install")), qPrintable(text));
        QVERIFY2(text.contains(QStringLiteral("'restore' is not install")), qPrintable(text));
        QVERIFY2(!text.contains(QStringLiteral("install:")), qPrintable(text));
    }

private:
    static QString leverLog(const Fixture& f)
    {
        QFile log(QFileInfo(f.appSettingsIni).absolutePath() + QStringLiteral("/update-test.log"));
        return log.open(QIODevice::ReadOnly) ? QString::fromUtf8(log.readAll()) : QString();
    }
};

// A stall outside waitFor - a file operation or a probe that never returns on this platform - would
// otherwise hang until the harness' timeout with the output still in a pipe buffer, which reads as
// nothing at all. Flush what ran and give up instead, so the last test named is where it stalled.
// Progress is a test starting or waitFor still waiting, so a suite that is merely slow keeps going.
static void abortIfStalled()
{
    constexpr long long stalledMs = 60'000;
    for (;;) {
        std::this_thread::sleep_for(std::chrono::seconds(5));
        if (nowMs() - g_progress.load() < stalledMs)
            continue;
        std::fflush(stdout);
        std::fprintf(stderr, "FAIL!  : TestUpdate made no progress for 60 s (the last test above is where it stalled)\n");
        std::fflush(stderr);
        std::_Exit(3);
    }
}

int main(int argc, char** argv)
{
    noteProgress();
    std::thread(abortIfStalled).detach();
    QCoreApplication app(argc, argv);
    TestUpdate tc;
    return QTest::qExec(&tc, argc, argv);
}
#include "tst_update.moc"
