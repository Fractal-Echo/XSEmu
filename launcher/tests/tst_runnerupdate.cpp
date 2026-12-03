// Installed runners checked against their own GitHub repository: a newer release (with its published
// digest, or without one, which is then labelled unverified) or a newer commit on the default branch.
// The check runs over HTTP against a local stand-in for the REST API, its answers are cached on disk
// with their time, and an update is a deliberate install that keeps the working copy until the new one
// has passed its check.
#include "AppSettings.h"
#include "CustomRunner.h"
#include "Paths.h"
#include "Runner.h"
#include "RunnerManager.h"
#include "RunnerUpdate.h"
#include "app/Services.h"
#include "pages/RunnerUi.h"
#include "shell/MainWindow.h"
#include "theme/Theme.h"
#include "widgets/Badge.h"
#include "widgets/Dialog.h"

#include <QAbstractButton>
#include <QApplication>
#include <QCryptographicHash>
#include <QDir>
#include <QFile>
#include <QFileInfo>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QLabel>
#include <QPointer>
#include <QProcess>
#include <QSignalSpy>
#include <QStandardPaths>
#include <QTcpServer>
#include <QTcpSocket>
#include <QTemporaryDir>
#include <QTest>
#include <QUrl>

#include <memory>
#include <tuple>

namespace {

// A test click goes to the point in the window where the button is, and a dialog's card rises into
// place while it fades in: wait until it has settled (the card drops its fade-in effect) and the
// button is what lies under that point, so the press and the release both land on it.
bool settledUnder(QAbstractButton* button)
{
    return button && QTest::qWaitFor([button] {
        QWidget* card = button->parentWidget();
        while (card && card->objectName() != QLatin1String("dialogCard"))
            card = card->parentWidget();
        QWidget* top = button->window();
        return (!card || !card->graphicsEffect()) && top->childAt(top->mapFromGlobal(button->mapToGlobal(button->rect().center()))) == button;
    }, 5000);
}

// The GitHub REST API as far as a runner check uses it: one GET per runner, answered from a table.
class FakeGitHub : public QObject {
public:
    struct Reply {
        int status = 200;
        QByteArray body;
    };

    FakeGitHub()
    {
        m_server.listen(QHostAddress::LocalHost);
        connect(&m_server, &QTcpServer::newConnection, this, [this] {
            while (QTcpSocket* socket = m_server.nextPendingConnection()) {
                connect(socket, &QTcpSocket::readyRead, socket, [this, socket] { serve(socket); });
                connect(socket, &QTcpSocket::disconnected, socket, &QObject::deleteLater);
            }
        });
    }

    QString base() const { return QStringLiteral("http://127.0.0.1:%1").arg(m_server.serverPort()); }

    QHash<QString, Reply> routes; // "path?query", as the request line carries it
    QStringList asked;

private:
    void serve(QTcpSocket* socket)
    {
        QByteArray& buffer = m_buffers[socket];
        buffer += socket->readAll();
        const qsizetype end = buffer.indexOf("\r\n\r\n");
        if (end < 0)
            return;
        const QList<QByteArray> lines = buffer.left(end).split('\n');
        buffer.clear();
        const QString path = QString::fromLatin1(lines.first().split(' ').value(1));
        asked << path;
        const Reply reply = routes.value(path, Reply{404, "{\"message\":\"Not Found\"}"});
        const QByteArray out = "HTTP/1.1 " + QByteArray::number(reply.status) + " X\r\nContent-Type: application/json\r\nContent-Length: "
                               + QByteArray::number(reply.body.size()) + "\r\nConnection: close\r\n\r\n" + reply.body;
        socket->write(out);
        socket->disconnectFromHost();
    }

    QTcpServer m_server;
    QHash<QTcpSocket*, QByteArray> m_buffers;
};

QByteArray readAll(const QString& path)
{
    QFile f(path);
    return f.open(QIODevice::ReadOnly) ? f.readAll() : QByteArray();
}

QString sha256(const QString& path)
{
    QFile f(path);
    QCryptographicHash hash(QCryptographicHash::Sha256);
    if (!f.open(QIODevice::ReadOnly))
        return {};
    hash.addData(&f);
    return QString::fromLatin1(hash.result().toHex());
}

void writeFile(const QString& path, const QByteArray& bytes)
{
    QDir().mkpath(QFileInfo(path).absolutePath());
    QFile f(path);
    QVERIFY(f.open(QIODevice::WriteOnly | QIODevice::Truncate));
    f.write(bytes);
}

QJsonObject releaseAsset(const QString& name, const QString& url, const QString& digest = {})
{
    QJsonObject o{{QStringLiteral("name"), name}, {QStringLiteral("browser_download_url"), url}, {QStringLiteral("state"), QStringLiteral("uploaded")}};
    if (!digest.isEmpty())
        o.insert(QStringLiteral("digest"), QStringLiteral("sha256:") + digest);
    return o;
}

QByteArray releaseBody(const QString& tag, const QList<QJsonObject>& assets)
{
    QJsonArray array;
    for (const QJsonObject& a : assets)
        array.append(a);
    return QJsonDocument(QJsonObject{{QStringLiteral("tag_name"), tag},
                                     {QStringLiteral("published_at"), QStringLiteral("2026-11-28T10:00:00Z")},
                                     {QStringLiteral("assets"), array}})
        .toJson();
}

QJsonObject releaseJson(const QString& tag, const QString& asset, const QString& url, const QString& digest, bool prerelease = false)
{
    return QJsonObject{{QStringLiteral("tag_name"), tag},
                       {QStringLiteral("published_at"), QStringLiteral("2026-11-28T10:00:00Z")},
                       {QStringLiteral("prerelease"), prerelease},
                       {QStringLiteral("assets"), QJsonArray{releaseAsset(asset, url, digest)}}};
}

QByteArray releasesBody(const QList<QJsonObject>& releases)
{
    QJsonArray array;
    for (const QJsonObject& release : releases)
        array.append(release);
    return QJsonDocument(array).toJson();
}

QByteArray tagsBody(const QList<QPair<QString, QString>>& tags)
{
    QJsonArray array;
    for (const auto& [name, sha] : tags)
        array.append(QJsonObject{{QStringLiteral("name"), name}, {QStringLiteral("commit"), QJsonObject{{QStringLiteral("sha"), sha}}}});
    return QJsonDocument(array).toJson();
}

QByteArray commitsBody(const QStringList& shas)
{
    QJsonArray array;
    for (const QString& sha : shas)
        array.append(QJsonObject{{QStringLiteral("sha"), sha},
                                 {QStringLiteral("commit"), QJsonObject{{QStringLiteral("committer"), QJsonObject{{QStringLiteral("date"), QStringLiteral("2026-11-28T10:00:00Z")}}}}}});
    return QJsonDocument(array).toJson();
}

QByteArray commitsBody(const QString& sha)
{
    return QJsonDocument(QJsonArray{QJsonObject{{QStringLiteral("sha"), sha},
                                                {QStringLiteral("commit"), QJsonObject{{QStringLiteral("committer"), QJsonObject{{QStringLiteral("date"), QStringLiteral("2026-11-28T10:00:00Z")}}}}}}})
        .toJson();
}

// Gitea and Forgejo answer in their own shapes: a release asset carries a download URL and no digest
// or state, a commit carries "created" beside the commit's own dates, a tag's commit is {sha, url}.
QJsonObject giteaRelease(const QString& tag, const QString& asset, const QString& url)
{
    return QJsonObject{{QStringLiteral("id"), 2415},
                       {QStringLiteral("tag_name"), tag},
                       {QStringLiteral("draft"), false},
                       {QStringLiteral("prerelease"), false},
                       {QStringLiteral("published_at"), QStringLiteral("2026-12-02T01:25:11Z")},
                       {QStringLiteral("assets"), QJsonArray{QJsonObject{{QStringLiteral("id"), 167},
                                                                         {QStringLiteral("name"), asset},
                                                                         {QStringLiteral("size"), 19097088},
                                                                         {QStringLiteral("uuid"), QStringLiteral("9fb3d53b-f357-4565-9b53-5e28c33bcb1d")},
                                                                         {QStringLiteral("browser_download_url"), url},
                                                                         {QStringLiteral("type"), QStringLiteral("attachment")}}}}};
}

QByteArray giteaCommits(const QStringList& shas)
{
    QJsonArray array;
    for (const QString& sha : shas)
        array.append(QJsonObject{{QStringLiteral("sha"), sha},
                                 {QStringLiteral("created"), QStringLiteral("2026-11-30T22:33:09-06:00")},
                                 {QStringLiteral("commit"), QJsonObject{{QStringLiteral("committer"), QJsonObject{{QStringLiteral("date"), QStringLiteral("2026-11-30T22:33:09-06:00")}}}}}});
    return QJsonDocument(array).toJson();
}

QStringList shown(const QWidget* root)
{
    QStringList out;
    for (const QLabel* label : root->findChildren<QLabel*>()) {
        if (label->isVisibleTo(root) && !label->text().isEmpty())
            out << label->text();
    }
    for (const Badge* badge : root->findChildren<Badge*>()) {
        if (badge->isVisibleTo(root) && !badge->text().isEmpty())
            out << badge->text();
    }
    return out;
}

bool anyContains(const QStringList& texts, const QString& needle)
{
    for (const QString& text : texts) {
        if (text.contains(needle, Qt::CaseInsensitive))
            return true;
    }
    return false;
}

}

class TestRunnerUpdate : public QObject {
    Q_OBJECT
private slots:
    void initTestCase();
    void newerReleaseWithADigestIsAVerifiedUpdate();
    void aReleaseWithoutADigestIsUnverified();
    void theSameTagIsNotAnUpdate();
    void aRateLimitKeepsThePreviousResultQuietly();
    void aNewerCommitOffersACommitUpdate();
    void theCacheIsReusedAndAManualCheckRefreshesIt();
    void anInstalledPinIsNeverDowngraded();
    void aFreshInstallStillTakesTheCompiledPin();
    void aFailedUpdateKeepsTheWorkingInstall();
    void aSourceUpdateBuildsTheNewCommit();
    void aRebuildInAnotherFolderKeepsTheInstalledVersion();
    void theRunnersPageOffersUpdatesAndChecksOnAClick();
    void theCheckButtonFollowsTheFirstInstall();
    void theCardPicksAVersionAndRollsBack();
    void theConfirmationInstallsOnlyTheVersionItShowed();
    void aReinstallShowsTheTargetItWillInstall();
    void aRepairKeepsTheInstalledRelease();
    void aCustomRunnerIsNeverOfferedAnUpstreamCommit();
    void thePickerListsTheNewestReleasesFirst();
    void aChosenReleaseInstallsAndRollsBack();
    void aSourcePickerListsTagsAndCommits();
    void aReleaseNamedForItsVersionAndCommitIsFollowed();
    void aGiteaForgeIsAskedAtItsOwnApi();
    void aGiteaForgeListsVersions();
    void aRefusingForgeHandsTheCheckToItsMirrors();
    void aRefusingForgeHandsTheVersionListToItsMirrors();
    void theCardNamesTheMirrorACopyCameFrom();
    void aMirrorNeverSetsAPin();

private:
    // A manager with no cached answers, pointed at the local API.
    std::unique_ptr<RunnerManager> freshManager();
    // runner.json plus a program, as an install leaves them.
    void installedRecord(const RunnerSpec& spec, const QString& version);
    QString runnerJson(const QString& id) const;
    void clearInstalledRecords();
    QString installId() const { return QStringLiteral("kelvaroq"); }
    QString sourceId() const { return QStringLiteral("victory-dexnom"); }

    QTemporaryDir m_dir;
    FakeGitHub m_github;
    QString m_pin;       // the source build's pinned commit (or 40 fake hex without git)
    QString m_tip;       // the newer commit the repository has now
    QString m_enginePin; // the release asset the pin installs
    QString m_engineNew; // the newer release's asset
    QString m_engineBad; // an asset whose content does not match the digest the release publishes
    bool m_haveGit = false;
};

void TestRunnerUpdate::initTestCase()
{
    QVERIFY(m_dir.isValid());
    qputenv("XSEMU_RUNNERS_DIR", m_dir.filePath(QStringLiteral("runners")).toUtf8());
    qputenv("XSEMU_LAUNCHER_DATA", m_dir.filePath(QStringLiteral("launcher")).toUtf8());
    qputenv("XCL_DATA_ROOT", m_dir.filePath(QStringLiteral("xcl")).toUtf8());
    qputenv("XSEMU_GITHUB_API", m_github.base().toUtf8());

    m_enginePin = m_dir.filePath(QStringLiteral("engine-pin.bin"));
    m_engineNew = m_dir.filePath(QStringLiteral("engine-new.bin"));
    m_engineBad = m_dir.filePath(QStringLiteral("engine-bad.bin"));
    writeFile(m_enginePin, "pin build\n");
    writeFile(m_engineNew, "new build\n");
    writeFile(m_engineBad, "not what the digest says\n");

    m_haveGit = !QStandardPaths::findExecutable(QStringLiteral("git")).isEmpty();
    m_pin = QString(40, QLatin1Char('a'));
    m_tip = QString(40, QLatin1Char('b'));
    QString repo;
    QJsonArray buildSteps;
    if (m_haveGit) {
        repo = m_dir.filePath(QStringLiteral("repo"));
        QVERIFY(QDir().mkpath(repo));
        const QStringList id = {QStringLiteral("-c"), QStringLiteral("user.name=t"), QStringLiteral("-c"), QStringLiteral("user.email=t@t")};
        const auto git = [&repo](const QStringList& args) {
            QProcess p;
            p.setWorkingDirectory(repo);
            p.start(QStringLiteral("git"), args);
            return p.waitForFinished(30000) && p.exitCode() == 0;
        };
        QVERIFY(git({QStringLiteral("init"), QStringLiteral("-q")}));
        writeFile(QDir(repo).filePath(QStringLiteral("Cargo.toml")), "[workspace]\n");
        QVERIFY(git({QStringLiteral("add"), QStringLiteral("Cargo.toml")}));
        QVERIFY(git(id + QStringList{QStringLiteral("commit"), QStringLiteral("-q"), QStringLiteral("-m"), QStringLiteral("pin")}));
        QProcess rev;
        rev.setWorkingDirectory(repo);
        rev.start(QStringLiteral("git"), {QStringLiteral("rev-parse"), QStringLiteral("HEAD")});
        QVERIFY(rev.waitForFinished());
        m_pin = QString::fromLatin1(rev.readAllStandardOutput()).trimmed();
        writeFile(QDir(repo).filePath(QStringLiteral("Cargo.toml")), "[workspace]\n# newer\n");
        QVERIFY(git({QStringLiteral("add"), QStringLiteral("Cargo.toml")}));
        QVERIFY(git(id + QStringList{QStringLiteral("commit"), QStringLiteral("-q"), QStringLiteral("-m"), QStringLiteral("tip")}));
        rev.start(QStringLiteral("git"), {QStringLiteral("rev-parse"), QStringLiteral("HEAD")});
        QVERIFY(rev.waitForFinished());
        m_tip = QString::fromLatin1(rev.readAllStandardOutput()).trimmed();
        // the update fetches a commit by id, not only a branch tip
        QVERIFY(git({QStringLiteral("config"), QStringLiteral("uploadpack.allowReachableSHA1InWant"), QStringLiteral("true")}));
        buildSteps.append(QJsonArray{QStringLiteral("git"), QStringLiteral("archive"), QStringLiteral("-o"), QStringLiteral("{targetDir}/runner.tar"), QStringLiteral("HEAD")});
    }

    // re-pin the runners these tests install before the curated list is first read
    QJsonObject feed;
    for (const auto& [id, tag, asset, engine] : {std::tuple{QStringLiteral("kelvaroq"), QStringLiteral("v0.2.0"), QStringLiteral("kelvaroq-engine.exe"), m_enginePin},
                                                std::tuple{QStringLiteral("percyscarlett"), QStringLiteral("v1.0.0"), QStringLiteral("percyscarlett-engine.exe"), m_enginePin}}) {
        feed.insert(id, QJsonObject{{QStringLiteral("tag"), tag},
                                    {QStringLiteral("asset"), asset},
                                    {QStringLiteral("sha256"), sha256(engine)},
                                    {QStringLiteral("url"), QUrl::fromLocalFile(engine).toString()},
                                    {QStringLiteral("executable"), asset}});
    }
    QJsonObject source{{QStringLiteral("commit"), m_pin},
                       {QStringLiteral("repo"), QStringLiteral("Mars/VIctory")},
                       {QStringLiteral("executable"), QStringLiteral("runner.tar")}};
    if (m_haveGit) {
        // the API is asked about the GitHub repository, the commit is fetched from the local copy of it
        source.insert(QStringLiteral("remotes"), QJsonArray{QUrl::fromLocalFile(repo).toString()});
        source.insert(QStringLiteral("buildSteps"), buildSteps);
        source.insert(QStringLiteral("artifacts"), QJsonObject{{QStringLiteral("runner.tar"), QStringLiteral("runner.tar")}});
    }
    feed.insert(sourceId(), source);
    // VIctory-SandBar at its curated pin, only lifted off Windows
    feed.insert(QStringLiteral("sandbar"), QJsonObject{{QStringLiteral("keep"), true}});
    const QString feedPath = m_dir.filePath(QStringLiteral("feed.json"));
    writeFile(feedPath, QJsonDocument(feed).toJson());
    qputenv("XSEMU_RUNNER_FEED", feedPath.toUtf8());

    QVERIFY(Runners::find(installId()) != nullptr);
    QCOMPARE(Runners::find(installId())->pinnedVersion(), QStringLiteral("v0.2.0"));
    QCOMPARE(Runners::find(sourceId())->pinnedVersion(), m_pin.left(7));
    Theme::instance().install(*qApp);
}

std::unique_ptr<RunnerManager> TestRunnerUpdate::freshManager()
{
    QFile::remove(QDir(Paths::launcherDataDir()).filePath(QStringLiteral("runner-updates.json")));
    m_github.routes.clear();
    m_github.asked.clear();
    qputenv("XSEMU_GITHUB_API", m_github.base().toUtf8());
    return std::make_unique<RunnerManager>();
}

QString TestRunnerUpdate::runnerJson(const QString& id) const { return QDir(Paths::runnerDir(id)).filePath(QStringLiteral("runner.json")); }

void TestRunnerUpdate::clearInstalledRecords()
{
    for (const RunnerSpec& spec : Runners::curated()) {
        if (!spec.shipsWithLauncher())
            QFile::remove(runnerJson(spec.id));
    }
}

void TestRunnerUpdate::installedRecord(const RunnerSpec& spec, const QString& version)
{
    const QString exe = QDir(spec.installDir()).filePath(spec.executable);
    writeFile(exe, "installed build\n");
    writeFile(runnerJson(spec.id), QJsonDocument(QJsonObject{{QStringLiteral("id"), spec.id},
                                                              {QStringLiteral("version"), version},
                                                              {QStringLiteral("executable"), spec.executable},
                                                              {QStringLiteral("installedAt"), QStringLiteral("2026-11-01T10:00:00Z")}})
                                           .toJson());
}

void TestRunnerUpdate::newerReleaseWithADigestIsAVerifiedUpdate()
{
    auto manager = freshManager();
    const RunnerSpec* spec = Runners::find(installId());
    installedRecord(*spec, QStringLiteral("v0.2.0"));
    m_github.routes.insert(QStringLiteral("/repos/stellarr-studio/kelvaroq/releases/latest"),
                           {200, releaseBody(QStringLiteral("v0.2.1"),
                                             {releaseAsset(QStringLiteral("kelvaroq-engine.exe"), QUrl::fromLocalFile(m_engineNew).toString(), QString(64, QLatin1Char('c')))})});

    QSignalSpy done(&manager->updates(), &RunnerUpdate::finished);
    QVERIFY(manager->checkForUpdates());
    QVERIFY(done.wait(15000));
    QVERIFY2(done.first().at(0).toBool(), qPrintable(done.first().at(1).toString()));

    const RunnerManager::Status st = manager->status(installId());
    QCOMPARE(st.state, RunnerManager::State::UpdateAvailable);
    QCOMPARE(st.installedVersion, QStringLiteral("v0.2.0"));
    QCOMPARE(st.updateVersion, QStringLiteral("v0.2.1"));
    QVERIFY(st.updateFromUpstream);
    QVERIFY(st.updateVerified);
    QVERIFY(st.updateCheckedAt.isValid());
    QVERIFY(!st.updateCheckFailed);

    // the answer is cached with its time
    const QByteArray cache = readAll(manager->updates().cachePath());
    QVERIFY2(cache.contains("\"checkedAt\""), cache.constData());
    QVERIFY(cache.contains("\"tag\": \"v0.2.1\""));

    // the compiled pin is untouched: someone who never installed this runner still gets v0.2.0
    QCOMPARE(spec->pinnedVersion(), QStringLiteral("v0.2.0"));
}

void TestRunnerUpdate::aReleaseWithoutADigestIsUnverified()
{
    auto manager = freshManager();
    const RunnerSpec* spec = Runners::find(QStringLiteral("percyscarlett"));
    QVERIFY(spec);
    installedRecord(*spec, QStringLiteral("v1.0.0"));
    m_github.routes.insert(QStringLiteral("/repos/rpatty-dev/PercyScarlett/releases/latest"),
                           {200, releaseBody(QStringLiteral("v1.1.0"),
                                             {releaseAsset(QStringLiteral("percyscarlett-engine.exe"), QUrl::fromLocalFile(m_engineNew).toString())})});

    QSignalSpy done(&manager->updates(), &RunnerUpdate::finished);
    QVERIFY(manager->checkForUpdates());
    QVERIFY(done.wait(15000));
    QVERIFY(done.first().at(0).toBool());

    const RunnerManager::Status st = manager->status(QStringLiteral("percyscarlett"));
    QCOMPARE(st.state, RunnerManager::State::UpdateAvailable);
    QCOMPARE(st.updateVersion, QStringLiteral("v1.1.0"));
    QVERIFY(st.updateFromUpstream);
    QVERIFY(!st.updateVerified);
    QVERIFY(manager->updates().entry(QStringLiteral("percyscarlett")).sha256.isEmpty());
}

void TestRunnerUpdate::theSameTagIsNotAnUpdate()
{
    auto manager = freshManager();
    const RunnerSpec* spec = Runners::find(installId());
    installedRecord(*spec, QStringLiteral("v0.2.0"));
    m_github.routes.insert(QStringLiteral("/repos/stellarr-studio/kelvaroq/releases/latest"),
                           {200, releaseBody(QStringLiteral("v0.2.0"),
                                             {releaseAsset(QStringLiteral("kelvaroq-engine.exe"), QUrl::fromLocalFile(m_enginePin).toString(), sha256(m_enginePin))})});
    QSignalSpy done(&manager->updates(), &RunnerUpdate::finished);
    QVERIFY(manager->checkForUpdates());
    QVERIFY(done.wait(15000));
    QVERIFY(done.first().at(0).toBool());

    const RunnerManager::Status st = manager->status(installId());
    QCOMPARE(st.state, RunnerManager::State::Installed);
    QVERIFY(st.updateVersion.isEmpty());
    QVERIFY(!st.updateFromUpstream);
}

void TestRunnerUpdate::aRateLimitKeepsThePreviousResultQuietly()
{
    auto manager = freshManager();
    const RunnerSpec* spec = Runners::find(installId());
    installedRecord(*spec, QStringLiteral("v0.2.0"));
    const QString route = QStringLiteral("/repos/stellarr-studio/kelvaroq/releases/latest");
    m_github.routes.insert(route, {200, releaseBody(QStringLiteral("v0.2.1"),
                                                    {releaseAsset(QStringLiteral("kelvaroq-engine.exe"), QUrl::fromLocalFile(m_engineNew).toString(), QString(64, QLatin1Char('d')))})});
    QSignalSpy first(&manager->updates(), &RunnerUpdate::finished);
    QVERIFY(manager->checkForUpdates());
    QVERIFY(first.wait(15000));
    QVERIFY(first.first().at(0).toBool());
    const qint64 checked = manager->updates().checkedAt().toSecsSinceEpoch();
    QCOMPARE(manager->updates().entry(installId()).tag, QStringLiteral("v0.2.1"));

    // GitHub's unauthenticated rate limit for this pass
    m_github.routes.insert(route, {403, "{\"message\":\"API rate limit exceeded for 203.0.113.7\"}"});
    QSignalSpy second(&manager->updates(), &RunnerUpdate::finished);
    QVERIFY(manager->checkForUpdates());
    QVERIFY(second.wait(15000));
    QCOMPARE(second.first().at(0).toBool(), false);
    QVERIFY(manager->updates().failed());
    QVERIFY2(manager->updates().quietError().contains(QStringLiteral("rate limit"), Qt::CaseInsensitive),
             qPrintable(manager->updates().quietError()));
    // the previous answer and its time are kept, and nothing is installed or uninstalled
    QCOMPARE(manager->updates().entry(installId()).tag, QStringLiteral("v0.2.1"));
    QCOMPARE(manager->updates().checkedAt().toSecsSinceEpoch(), checked);
    const RunnerManager::Status after = manager->status(installId());
    QCOMPARE(after.state, RunnerManager::State::UpdateAvailable);
    QCOMPARE(after.updateVersion, QStringLiteral("v0.2.1"));
    QVERIFY(after.updateCheckFailed);

    // a network that is simply not there is just as quiet
    qputenv("XSEMU_GITHUB_API", "http://127.0.0.1:9");
    QSignalSpy third(&manager->updates(), &RunnerUpdate::finished);
    QVERIFY(manager->checkForUpdates());
    QVERIFY(third.wait(20000));
    QCOMPARE(third.first().at(0).toBool(), false);
    QVERIFY(manager->updates().failed());
    QCOMPARE(manager->updates().entry(installId()).tag, QStringLiteral("v0.2.1"));
    QCOMPARE(manager->updates().checkedAt().toSecsSinceEpoch(), checked);
    QCOMPARE(manager->status(installId()).updateVersion, QStringLiteral("v0.2.1"));
}

void TestRunnerUpdate::aNewerCommitOffersACommitUpdate()
{
    auto manager = freshManager();
    const RunnerSpec* spec = Runners::find(sourceId());
    QVERIFY(spec);
    installedRecord(*spec, m_pin.left(7));
    const QString route = QStringLiteral("/repos/Mars/VIctory/commits?per_page=1");
    m_github.routes.insert(route, {200, commitsBody(m_tip)});
    QSignalSpy done(&manager->updates(), &RunnerUpdate::finished);
    QVERIFY(manager->checkForUpdates());
    QVERIFY(done.wait(15000));
    QVERIFY(done.first().at(0).toBool());

    RunnerManager::Status st = manager->status(sourceId());
    QCOMPARE(st.state, RunnerManager::State::UpdateAvailable);
    QCOMPARE(st.updateVersion, QStringLiteral("commit ") + m_tip.left(7));
    QVERIFY(st.updateFromUpstream);
    QVERIFY(st.updateVerified); // an exact commit id is its own check

    // the installed commit being the newest one means there is nothing to do, pin or no pin
    m_github.routes.insert(route, {200, commitsBody(m_pin)});
    QSignalSpy again(&manager->updates(), &RunnerUpdate::finished);
    QVERIFY(manager->checkForUpdates());
    QVERIFY(again.wait(15000));
    QVERIFY(again.first().at(0).toBool());
    st = manager->status(sourceId());
    QCOMPARE(st.state, RunnerManager::State::Installed);
    QVERIFY(st.updateVersion.isEmpty());
}

void TestRunnerUpdate::theCacheIsReusedAndAManualCheckRefreshesIt()
{
    qint64 checked = 0;
    {
        auto manager = freshManager();
        installedRecord(*Runners::find(installId()), QStringLiteral("v0.2.0"));
        m_github.routes.insert(QStringLiteral("/repos/stellarr-studio/kelvaroq/releases/latest"),
                               {200, releaseBody(QStringLiteral("v0.2.1"),
                                                 {releaseAsset(QStringLiteral("kelvaroq-engine.exe"), QUrl::fromLocalFile(m_engineNew).toString(), QString(64, QLatin1Char('e')))})});
        QSignalSpy done(&manager->updates(), &RunnerUpdate::finished);
        QVERIFY(manager->checkForUpdates());
        QVERIFY(done.wait(15000));
        QVERIFY(done.first().at(0).toBool());
        checked = manager->updates().checkedAt().toSecsSinceEpoch();
        QVERIFY(checked > 0);
    }

    // a new launcher instance reads the cache: the answer and its time, without a single request
    m_github.asked.clear();
    auto manager = std::make_unique<RunnerManager>();
    QCOMPARE(manager->updates().entry(installId()).tag, QStringLiteral("v0.2.1"));
    QCOMPARE(manager->updates().checkedAt().toSecsSinceEpoch(), checked);
    QCOMPARE(m_github.asked.size(), 0);
    QCOMPARE(manager->status(installId()).updateVersion, QStringLiteral("v0.2.1"));

    // the manual check asks again and replaces both the answer and its time
    m_github.routes.insert(QStringLiteral("/repos/stellarr-studio/kelvaroq/releases/latest"),
                           {200, releaseBody(QStringLiteral("v0.2.2"),
                                             {releaseAsset(QStringLiteral("kelvaroq-engine.exe"), QUrl::fromLocalFile(m_engineNew).toString(), QString(64, QLatin1Char('f')))})});
    QSignalSpy done(&manager->updates(), &RunnerUpdate::finished);
    QVERIFY(manager->checkForUpdates());
    QVERIFY(done.wait(15000));
    QVERIFY(done.first().at(0).toBool());
    QCOMPARE(manager->updates().entry(installId()).tag, QStringLiteral("v0.2.2"));
    QVERIFY(manager->updates().checkedAt().toSecsSinceEpoch() >= checked);
    QCOMPARE(manager->status(installId()).updateVersion, QStringLiteral("v0.2.2"));
    QVERIFY(readAll(manager->updates().cachePath()).contains("\"tag\": \"v0.2.2\""));
}

void TestRunnerUpdate::anInstalledPinIsNeverDowngraded()
{
    auto manager = freshManager();
    const RunnerSpec* spec = Runners::find(installId());
    installedRecord(*spec, QStringLiteral("v0.2.0"));
    QCOMPARE(spec->pinnedVersion(), QStringLiteral("v0.2.0"));
    // upstream's newest release is older than what is installed and than the pin
    m_github.routes.insert(QStringLiteral("/repos/stellarr-studio/kelvaroq/releases/latest"),
                           {200, releaseBody(QStringLiteral("v0.1.0"),
                                             {releaseAsset(QStringLiteral("kelvaroq-engine.exe"), QUrl::fromLocalFile(m_enginePin).toString(), sha256(m_enginePin))})});
    QSignalSpy done(&manager->updates(), &RunnerUpdate::finished);
    QVERIFY(manager->checkForUpdates());
    QVERIFY(done.wait(15000));
    QVERIFY(done.first().at(0).toBool());

    const RunnerManager::Status st = manager->status(installId());
    QCOMPARE(st.state, RunnerManager::State::Installed);
    QVERIFY(st.updateVersion.isEmpty());
    QCOMPARE(st.pinnedVersion, QStringLiteral("v0.2.0"));
    // the cache still has the answer, and it is not offered
    QCOMPARE(manager->updates().entry(installId()).tag, QStringLiteral("v0.1.0"));
    QVERIFY(!manager->updates().entry(installId()).isNewerThan(st.installedVersion));
}

void TestRunnerUpdate::aFreshInstallStillTakesTheCompiledPin()
{
    auto manager = freshManager();
    QSignalSpy installed(&*manager, &RunnerManager::installFinished);
    QVERIFY(manager->install(installId()));
    QVERIFY(installed.wait(30000));
    QVERIFY(installed.first().at(1).toBool());
    m_github.routes.insert(QStringLiteral("/repos/stellarr-studio/kelvaroq/releases/latest"),
                           {200, releaseBody(QStringLiteral("v0.2.1"),
                                             {releaseAsset(QStringLiteral("kelvaroq-engine.exe"), QUrl::fromLocalFile(m_engineNew).toString(), QString(64, QLatin1Char('2')))})});
    QSignalSpy checked(&manager->updates(), &RunnerUpdate::finished);
    QVERIFY(manager->checkForUpdates());
    QVERIFY(checked.wait(15000));
    QCOMPARE(manager->status(installId()).updateVersion, QStringLiteral("v0.2.1"));

    // the runner is removed; the cached answer for it stays, and a fresh install still takes the pin
    QSignalSpy gone(&*manager, &RunnerManager::uninstalled);
    QString error;
    QVERIFY2(manager->uninstall(installId(), &error), qPrintable(error));
    QVERIFY(gone.wait(15000));
    QCOMPARE(manager->status(installId()).state, RunnerManager::State::NotInstalled);
    QSignalSpy again(&*manager, &RunnerManager::installFinished);
    QVERIFY2(manager->install(installId(), &error), qPrintable(error));
    QVERIFY(again.wait(30000));
    QVERIFY2(again.first().at(1).toBool(), qPrintable(again.first().at(2).toString()));
    QCOMPARE(manager->status(installId()).installedVersion, QStringLiteral("v0.2.0"));
    QCOMPARE(manager->status(installId()).state, RunnerManager::State::UpdateAvailable); // the newer release is still offered
    QCOMPARE(manager->status(installId()).updateVersion, QStringLiteral("v0.2.1"));
}

void TestRunnerUpdate::aFailedUpdateKeepsTheWorkingInstall()
{
    auto manager = freshManager();
    const RunnerSpec* spec = Runners::find(installId());
    // a copy an earlier test left, with its kept one, would be a previousVersion this test did not make
    QDir(spec->installDir()).removeRecursively();
    QDir(spec->installDir() + QStringLiteral(".old")).removeRecursively();
    QFile::remove(runnerJson(installId()));
    const QString executable = QDir(spec->installDir()).filePath(spec->executable);
    QSignalSpy installed(&*manager, &RunnerManager::installFinished);
    QVERIFY(manager->install(installId()));
    QVERIFY(installed.wait(30000));
    QVERIFY2(installed.first().at(1).toBool(), qPrintable(installed.first().at(2).toString()));
    QCOMPARE(manager->status(installId()).state, RunnerManager::State::Installed);
    QCOMPARE(manager->status(installId()).installedVersion, QStringLiteral("v0.2.0"));
    QCOMPARE(readAll(executable), QByteArray("pin build\n"));

    // the release's digest is for other bytes than the asset it names
    const QString route = QStringLiteral("/repos/stellarr-studio/kelvaroq/releases/latest");
    m_github.routes.insert(route, {200, releaseBody(QStringLiteral("v0.2.1"),
                                                    {releaseAsset(QStringLiteral("kelvaroq-engine.exe"), QUrl::fromLocalFile(m_engineNew).toString(), sha256(m_engineBad))})});
    QSignalSpy checked(&manager->updates(), &RunnerUpdate::finished);
    QVERIFY(manager->checkForUpdates());
    QVERIFY(checked.wait(15000));
    QVERIFY(checked.first().at(0).toBool());
    QCOMPARE(manager->status(installId()).updateVersion, QStringLiteral("v0.2.1"));

    QSignalSpy failed(&*manager, &RunnerManager::installFinished);
    QVERIFY(manager->install(installId()));
    QVERIFY(failed.wait(30000));
    QCOMPARE(failed.first().at(1).toBool(), false);
    const RunnerManager::Status after = manager->status(installId());
    QVERIFY2(after.error.contains(QStringLiteral("SHA-256")), qPrintable(after.error));
    QCOMPARE(after.installedVersion, QStringLiteral("v0.2.0"));
    QVERIFY(manager->isRunnable(installId()));
    QCOMPARE(readAll(executable), QByteArray("pin build\n")); // the working copy was never replaced
    QCOMPARE(after.state, RunnerManager::State::UpdateAvailable); // and the update is still offered

    // the same release with the right digest replaces it, and the older pin is not offered afterwards
    m_github.routes.insert(route, {200, releaseBody(QStringLiteral("v0.2.1"),
                                                    {releaseAsset(QStringLiteral("kelvaroq-engine.exe"), QUrl::fromLocalFile(m_engineNew).toString(), sha256(m_engineNew))})});
    QSignalSpy rechecked(&manager->updates(), &RunnerUpdate::finished);
    QVERIFY(manager->checkForUpdates());
    QVERIFY(rechecked.wait(15000));
    QVERIFY(rechecked.first().at(0).toBool());
    QSignalSpy updated(&*manager, &RunnerManager::installFinished);
    QVERIFY(manager->install(installId()));
    QVERIFY(updated.wait(30000));
    QVERIFY2(updated.first().at(1).toBool(), qPrintable(updated.first().at(2).toString()));
    const RunnerManager::Status done = manager->status(installId());
    QCOMPARE(done.state, RunnerManager::State::Installed);
    QCOMPARE(done.installedVersion, QStringLiteral("v0.2.1"));
    QVERIFY(done.updateVersion.isEmpty());
    QCOMPARE(readAll(executable), QByteArray("new build\n"));
}

void TestRunnerUpdate::aSourceUpdateBuildsTheNewCommit()
{
    if (!m_haveGit)
        QSKIP("git is not installed");
    auto manager = freshManager();
    QSignalSpy installed(&*manager, &RunnerManager::installFinished);
    QVERIFY(manager->install(sourceId()));
    QVERIFY(installed.wait(60000));
    QVERIFY2(installed.first().at(1).toBool(), qPrintable(installed.first().at(2).toString()));
    QCOMPARE(manager->status(sourceId()).installedVersion, m_pin.left(7));

    m_github.routes.insert(QStringLiteral("/repos/Mars/VIctory/commits?per_page=1"), {200, commitsBody(m_tip)});
    QSignalSpy checked(&manager->updates(), &RunnerUpdate::finished);
    QVERIFY(manager->checkForUpdates());
    QVERIFY(checked.wait(15000));
    QVERIFY(checked.first().at(0).toBool());
    QCOMPARE(manager->status(sourceId()).updateVersion, QStringLiteral("commit ") + m_tip.left(7));

    QSignalSpy updated(&*manager, &RunnerManager::installFinished);
    QVERIFY(manager->install(sourceId()));
    QVERIFY(updated.wait(120000));
    QVERIFY2(updated.first().at(1).toBool(), qPrintable(updated.first().at(2).toString()));
    const RunnerManager::Status done = manager->status(sourceId());
    QCOMPARE(done.installedVersion, m_tip.left(7));
    QCOMPARE(done.state, RunnerManager::State::Installed); // the older pin is not an update
    QVERIFY(done.updateVersion.isEmpty());
    QVERIFY(QFileInfo::exists(done.executable));
}

void TestRunnerUpdate::theRunnersPageOffersUpdatesAndChecksOnAClick()
{
    QFile::remove(QDir(Paths::launcherDataDir()).filePath(QStringLiteral("runner-updates.json")));
    m_github.routes.clear();
    m_github.asked.clear();
    qputenv("XSEMU_GITHUB_API", m_github.base().toUtf8());
    installedRecord(*Runners::find(installId()), QStringLiteral("v0.2.0"));
    installedRecord(*Runners::find(QStringLiteral("percyscarlett")), QStringLiteral("v1.0.0"));
    const QString kelvaroqRoute = QStringLiteral("/repos/stellarr-studio/kelvaroq/releases/latest");
    const QString percyRoute = QStringLiteral("/repos/rpatty-dev/PercyScarlett/releases/latest");

    Services s;
    s.settings.setFirstLaunchDone(true);
    MainWindow w(s);
    w.resize(1280, 800);
    w.show();
    QVERIFY(QTest::qWaitForWindowExposed(&w));
    w.showPage(Page::Runners);
    QApplication::processEvents();

    auto* check = w.findChild<QAbstractButton*>(QStringLiteral("checkRunnerUpdates"));
    auto* checked = w.findChild<QLabel*>(QStringLiteral("runnerUpdateChecked"));
    QVERIFY(check && checked);
    QVERIFY(check->isEnabled());
    QVERIFY2(checked->text().contains(QStringLiteral("Not checked"), Qt::CaseInsensitive), qPrintable(checked->text()));
    // before any answer the source line carries the pin alone
    auto* source = w.findChild<QLabel*>(QStringLiteral("runnerSource-") + installId());
    QVERIFY(source);
    QVERIFY2(source->text().contains(QStringLiteral("pinned v0.2.0")), qPrintable(source->text()));
    QVERIFY2(!source->text().contains(QStringLiteral("latest")), qPrintable(source->text()));

    m_github.routes.insert(kelvaroqRoute, {200, releaseBody(QStringLiteral("v0.2.1"),
                                                            {releaseAsset(QStringLiteral("kelvaroq-engine.exe"), QUrl::fromLocalFile(m_engineNew).toString(), QString(64, QLatin1Char('1')))})});
    m_github.routes.insert(percyRoute, {200, releaseBody(QStringLiteral("v1.1.0"),
                                                         {releaseAsset(QStringLiteral("percyscarlett-engine.exe"), QUrl::fromLocalFile(m_engineNew).toString())})});
    QSignalSpy done(&s.runners.updates(), &RunnerUpdate::finished);
    QTest::mouseClick(check, Qt::LeftButton);
    // the page shows the pass from its first moment, not only once an answer arrives
    QVERIFY(s.runners.updates().checking());
    QCOMPARE(check->text(), QStringLiteral("Checking..."));
    QVERIFY(!check->isEnabled());
    QVERIFY(done.wait(15000));
    QApplication::processEvents();

    QWidget* kelvaroq = w.findChild<QWidget*>(QStringLiteral("runner-") + installId());
    QVERIFY(kelvaroq);
    const QStringList kelvaroqTexts = shown(kelvaroq);
    QVERIFY2(anyContains(kelvaroqTexts, QStringLiteral("Update available: v0.2.1")), qPrintable(kelvaroqTexts.join(QLatin1Char('|'))));
    QVERIFY2(anyContains(kelvaroqTexts, QStringLiteral("Verified")), qPrintable(kelvaroqTexts.join(QLatin1Char('|'))));
    // and the source line says the pin is behind, so a fresh install's older release is no surprise
    QVERIFY2(source->text().contains(QStringLiteral("pinned v0.2.0, latest v0.2.1 available")), qPrintable(source->text()));
    QVERIFY2(!anyContains(kelvaroqTexts, QStringLiteral("Unverified")), qPrintable(kelvaroqTexts.join(QLatin1Char('|'))));
    auto* update = kelvaroq->findChild<QAbstractButton*>(QStringLiteral("install-") + installId());
    QVERIFY(update && update->isVisibleTo(kelvaroq));
    QCOMPARE(update->text(), QStringLiteral("Update"));

    QWidget* percy = w.findChild<QWidget*>(QStringLiteral("runner-percyscarlett"));
    QVERIFY(percy);
    const QStringList percyTexts = shown(percy);
    QVERIFY2(anyContains(percyTexts, QStringLiteral("Update available: v1.1.0")), qPrintable(percyTexts.join(QLatin1Char('|'))));
    QVERIFY2(anyContains(percyTexts, QStringLiteral("Unverified")), qPrintable(percyTexts.join(QLatin1Char('|'))));
    // an unverified release is still what upstream has, so the line says it too
    auto* percySource = percy->findChild<QLabel*>(QStringLiteral("runnerSource-percyscarlett"));
    QVERIFY(percySource);
    QVERIFY2(percySource->text().contains(QStringLiteral("pinned v1.0.0, latest v1.1.0 available")), qPrintable(percySource->text()));
    QVERIFY(checked->text().contains(QStringLiteral("Checked"), Qt::CaseInsensitive));

    // a rate limit now: the cards keep their answer, the line says so quietly, and no error dialog opens
    m_github.routes.insert(kelvaroqRoute, {403, "{\"message\":\"API rate limit exceeded\"}"});
    m_github.routes.insert(percyRoute, {403, "{\"message\":\"API rate limit exceeded\"}"});
    QSignalSpy limited(&s.runners.updates(), &RunnerUpdate::finished);
    QTest::mouseClick(check, Qt::LeftButton);
    QVERIFY(limited.wait(15000));
    QApplication::processEvents();
    QVERIFY(limited.first().at(0).toBool() == false);
    QVERIFY(anyContains(shown(w.findChild<QWidget*>(QStringLiteral("runner-") + installId())), QStringLiteral("Update available: v0.2.1")));
    QVERIFY2(checked->text().contains(QStringLiteral("Couldn't check"), Qt::CaseInsensitive), qPrintable(checked->text()));
    int dialogs = 0;
    for (const Dialog* dialog : w.findChildren<Dialog*>())
        dialogs += dialog->isVisible() ? 1 : 0;
    QCOMPARE(dialogs, 0);

    // Update is a click that asks first; the unverified release says so before anything is downloaded
    auto* percyUpdate = percy->findChild<QAbstractButton*>(QStringLiteral("install-percyscarlett"));
    QVERIFY(percyUpdate && percyUpdate->isVisibleTo(percy));
    QCOMPARE(percyUpdate->text(), QStringLiteral("Update"));
    QTest::mouseClick(percyUpdate, Qt::LeftButton);
    QApplication::processEvents();
    Dialog* dialog = w.findChild<Dialog*>();
    QVERIFY(dialog && dialog->isVisible());
    const QStringList dialogTexts = shown(dialog);
    QVERIFY2(anyContains(dialogTexts, QStringLiteral("Unverified")), qPrintable(dialogTexts.join(QLatin1Char('|'))));
    QVERIFY2(anyContains(dialogTexts, QStringLiteral("v1.1.0")), qPrintable(dialogTexts.join(QLatin1Char('|'))));
    QVERIFY(s.runners.busyId().isEmpty()); // nothing has started: the click only asked
    QMetaObject::invokeMethod(dialog, "dismiss");
}

void TestRunnerUpdate::aRebuildInAnotherFolderKeepsTheInstalledVersion()
{
    Services s;
    s.settings.setGameFolders({});
    clearInstalledRecords();
    QCOMPARE(s.runners.status(installId()).state, RunnerManager::State::NotInstalled);
    QSignalSpy installed(&s.runners, &RunnerManager::installFinished);
    QVERIFY(s.runners.install(installId()));
    QVERIFY(installed.wait(30000));
    QVERIFY(installed.first().at(1).toBool());
    m_github.routes.insert(QStringLiteral("/repos/stellarr-studio/kelvaroq/releases/latest"),
                           {200, releaseBody(QStringLiteral("v0.2.1"),
                                             {releaseAsset(QStringLiteral("kelvaroq-engine.exe"), QUrl::fromLocalFile(m_engineNew).toString(), sha256(m_engineNew))})});
    QSignalSpy checked(&s.runners.updates(), &RunnerUpdate::finished);
    QVERIFY(s.runners.checkForUpdates());
    QVERIFY(checked.wait(15000));
    QSignalSpy updated(&s.runners, &RunnerManager::installFinished);
    QVERIFY(s.runners.install(installId()));
    QVERIFY(updated.wait(30000));
    QVERIFY2(updated.first().at(1).toBool(), qPrintable(updated.first().at(2).toString()));
    QCOMPARE(s.runners.status(installId()).installedVersion, QStringLiteral("v0.2.1"));

    // Rebuild there must make the installed version again, not fall back to the older pin
    const QString elsewhere = m_dir.filePath(QStringLiteral("Rebuilt/runners"));
    QSignalSpy moved(&s.runners, &RunnerManager::relocated);
    QString error;
    QVERIFY2(s.runners.relocate(installId(), elsewhere, RunnerManager::Relocation::Rebuild, &error), qPrintable(error));
    QVERIFY(moved.wait(60000));
    QVERIFY2(moved.first().at(1).toBool(), qPrintable(moved.first().at(2).toString()));
    const RunnerManager::Status st = s.runners.status(installId());
    QCOMPARE(st.installedVersion, QStringLiteral("v0.2.1"));
    QCOMPARE(st.state, RunnerManager::State::Installed);
    QVERIFY(st.updateVersion.isEmpty());
    QCOMPARE(QDir::cleanPath(st.executable), QDir::cleanPath(QDir(elsewhere).filePath(installId() + QStringLiteral("/app/kelvaroq-engine.exe"))));
    QVERIFY(QFileInfo::exists(st.executable));
}

void TestRunnerUpdate::theCardPicksAVersionAndRollsBack()
{
    QFile::remove(QDir(Paths::launcherDataDir()).filePath(QStringLiteral("runner-updates.json")));
    m_github.routes.clear();
    m_github.asked.clear();
    qputenv("XSEMU_GITHUB_API", m_github.base().toUtf8());
    const RunnerSpec* spec = Runners::find(installId());
    QDir(spec->installDir()).removeRecursively();
    QDir(spec->installDir() + QStringLiteral(".old")).removeRecursively();
    QFile::remove(runnerJson(installId()));
    installedRecord(*spec, QStringLiteral("v0.2.0"));

    Services s;
    s.settings.setFirstLaunchDone(true);
    MainWindow w(s);
    w.resize(1280, 800);
    w.show();
    QVERIFY(QTest::qWaitForWindowExposed(&w));
    w.showPage(Page::Runners);
    QApplication::processEvents();

    QWidget* card = w.findChild<QWidget*>(QStringLiteral("runner-") + installId());
    QVERIFY(card);
    auto* versions = card->findChild<QAbstractButton*>(QStringLiteral("versions-") + installId());
    auto* rollback = card->findChild<QAbstractButton*>(QStringLiteral("rollback-") + installId());
    QVERIFY(versions && versions->isVisibleTo(card));
    QVERIFY(rollback && !rollback->isVisibleTo(card));
    QVERIFY2(anyContains(shown(card), QStringLiteral("v0.2.0")), "the card names the installed version");

    m_github.routes.insert(QStringLiteral("/repos/stellarr-studio/kelvaroq/releases?per_page=20"),
                           {200, releasesBody({releaseJson(QStringLiteral("v0.2.1"), QStringLiteral("kelvaroq-engine.exe"),
                                                           QUrl::fromLocalFile(m_engineNew).toString(), sha256(m_engineNew)),
                                               releaseJson(QStringLiteral("v0.2.0"), QStringLiteral("kelvaroq-engine.exe"),
                                                           QUrl::fromLocalFile(m_enginePin).toString(), sha256(m_enginePin))})});
    QTest::mouseClick(versions, Qt::LeftButton);
    QApplication::processEvents();
    QPointer<Dialog> picker = w.findChild<Dialog*>(QStringLiteral("versionPicker"));
    QVERIFY(picker && picker->isVisible());
    // the redesigned dialog reveals its body: wait for the row to be seen, not just created
    QWidget* first = nullptr;
    QTRY_VERIFY((first = picker->findChild<QWidget*>(QStringLiteral("version-%1-v0.2.1").arg(installId()))) && first->isVisibleTo(picker));
    const QStringList texts = shown(picker);
    QVERIFY2(anyContains(texts, QStringLiteral("v0.2.1")), qPrintable(texts.join(QLatin1Char('|'))));
    QVERIFY2(anyContains(texts, QStringLiteral("Pinned")), qPrintable(texts.join(QLatin1Char('|'))));
    QVERIFY2(anyContains(texts, QStringLiteral("Installed")), qPrintable(texts.join(QLatin1Char('|'))));
    QVERIFY(!picker->findChild<QWidget*>(QStringLiteral("versionPickerEmpty")));

    // picking a row asks about that version, then installs exactly it
    auto* pick = picker->findChild<QAbstractButton*>(QStringLiteral("versionInstall-%1-v0.2.1").arg(installId()));
    QVERIFY(pick && pick->isVisibleTo(picker));
    QVERIFY2(pick->isEnabled(), qPrintable(QStringLiteral("a runner is busy: ") + s.runners.busyId()));
    QVERIFY(settledUnder(pick));
    QTest::mouseClick(pick, Qt::LeftButton);
    QPointer<Dialog> confirm;
    QTRY_VERIFY((confirm = w.findChild<Dialog*>(QStringLiteral("confirmVersion"))) && confirm->isVisible());
    QVERIFY2(anyContains(shown(confirm), QStringLiteral("Verified")), qPrintable(shown(confirm).join(QLatin1Char('|'))));
    QVERIFY(s.runners.busyId().isEmpty()); // the click only asked
    QSignalSpy installed(&s.runners, &RunnerManager::installFinished);
    auto* confirmed = confirm->findChild<QAbstractButton*>(QStringLiteral("confirmVersionInstall"));
    QVERIFY(settledUnder(confirmed));
    QTest::mouseClick(confirmed, Qt::LeftButton);
    QVERIFY(installed.wait(30000));
    QVERIFY2(installed.first().at(1).toBool(), qPrintable(installed.first().at(2).toString()));
    QCOMPARE(s.runners.status(installId()).installedVersion, QStringLiteral("v0.2.1"));
    // the picker closed when the install started (and deletes itself when it closes)
    QVERIFY(!picker || !picker->isVisible());

    // the card names the new version and offers the copy it kept
    QTRY_VERIFY(anyContains(shown(card), QStringLiteral("v0.2.1")));
    QVERIFY(rollback->isVisibleTo(card));
    QCOMPARE(rollback->text(), QStringLiteral("Roll back to v0.2.0"));
    QTest::mouseClick(rollback, Qt::LeftButton);
    QApplication::processEvents();
    QCOMPARE(s.runners.status(installId()).installedVersion, QStringLiteral("v0.2.0"));
    // the two swapped, so the button now offers the version rolled away from
    QVERIFY(rollback->isVisibleTo(card));
    QTRY_COMPARE(rollback->text(), QStringLiteral("Roll back to v0.2.1"));
    QVERIFY(anyContains(shown(card), QStringLiteral("Put v0.2.0 back.")));
}

void TestRunnerUpdate::theCheckButtonFollowsTheFirstInstall()
{
    clearInstalledRecords();
    QFile::remove(QDir(Paths::launcherDataDir()).filePath(QStringLiteral("runner-updates.json")));
    Services s;
    s.settings.setFirstLaunchDone(true);
    MainWindow w(s);
    w.resize(1280, 800);
    w.show();
    QVERIFY(QTest::qWaitForWindowExposed(&w));
    w.showPage(Page::Runners);
    QApplication::processEvents();
    auto* check = w.findChild<QAbstractButton*>(QStringLiteral("checkRunnerUpdates"));
    auto* checked = w.findChild<QLabel*>(QStringLiteral("runnerUpdateChecked"));
    QVERIFY(check && checked);
    QVERIFY(!check->isEnabled());
    QVERIFY2(checked->text().contains(QStringLiteral("No runners installed"), Qt::CaseInsensitive), qPrintable(checked->text()));

    QSignalSpy installed(&s.runners, &RunnerManager::installFinished);
    QVERIFY(s.runners.install(installId()));
    QVERIFY(installed.wait(30000));
    QVERIFY(installed.first().at(1).toBool());
    QApplication::processEvents();
    QVERIFY(check->isEnabled());
    QVERIFY2(!checked->text().contains(QStringLiteral("No runners installed"), Qt::CaseInsensitive), qPrintable(checked->text()));
}

void TestRunnerUpdate::theConfirmationInstallsOnlyTheVersionItShowed()
{
    auto manager = freshManager();
    const RunnerSpec* spec = Runners::find(installId());
    installedRecord(*spec, QStringLiteral("v0.2.0"));
    const QString route = QStringLiteral("/repos/stellarr-studio/kelvaroq/releases/latest");
    m_github.routes.insert(route, {200, releaseBody(QStringLiteral("v0.2.1"),
                                                    {releaseAsset(QStringLiteral("kelvaroq-engine.exe"), QUrl::fromLocalFile(m_engineNew).toString(), QString(64, QLatin1Char('3')))})});
    QSignalSpy checked(&manager->updates(), &RunnerUpdate::finished);
    QVERIFY(manager->checkForUpdates());
    QVERIFY(checked.wait(15000));
    QCOMPARE(manager->status(installId()).updateVersion, QStringLiteral("v0.2.1"));

    Services s;
    s.settings.setFirstLaunchDone(true);
    MainWindow w(s);
    w.resize(1280, 800);
    w.show();
    QVERIFY(QTest::qWaitForWindowExposed(&w));
    w.showPage(Page::Runners);
    QApplication::processEvents();
    QWidget* card = w.findChild<QWidget*>(QStringLiteral("runner-") + installId());
    QVERIFY(card);
    QTest::mouseClick(card->findChild<QAbstractButton*>(QStringLiteral("install-") + installId()), Qt::LeftButton);
    QApplication::processEvents();
    Dialog* dialog = w.findChild<Dialog*>();
    QVERIFY(dialog && dialog->isVisible());
    QVERIFY(anyContains(shown(dialog), QStringLiteral("v0.2.1")));

    // a check finds a newer release while the dialog is still open
    m_github.routes.insert(route, {200, releaseBody(QStringLiteral("v0.2.2"),
                                                    {releaseAsset(QStringLiteral("kelvaroq-engine.exe"), QUrl::fromLocalFile(m_engineNew).toString(), QString(64, QLatin1Char('4')))})});
    QSignalSpy rechecked(&s.runners.updates(), &RunnerUpdate::finished);
    QVERIFY(s.runners.checkForUpdates());
    QVERIFY(rechecked.wait(15000));
    QCOMPARE(s.runners.status(installId()).updateVersion, QStringLiteral("v0.2.2"));

    auto* go = dialog->findChild<QAbstractButton*>(QStringLiteral("confirmInstall"));
    QVERIFY(go);
    QTest::mouseClick(go, Qt::LeftButton);
    QApplication::processEvents();
    // it refuses rather than installing a release the dialog never showed
    QVERIFY(dialog->isVisible());
    QVERIFY2(anyContains(shown(dialog), QStringLiteral("changed")), qPrintable(shown(dialog).join(QLatin1Char('|'))));
    QVERIFY(s.runners.busyId().isEmpty());
    QCOMPARE(s.runners.status(installId()).installedVersion, QStringLiteral("v0.2.0"));
    QMetaObject::invokeMethod(dialog, "dismiss");
}

void TestRunnerUpdate::aReinstallShowsTheTargetItWillInstall()
{
    auto manager = freshManager();
    const RunnerSpec* spec = Runners::find(installId());
    installedRecord(*spec, QStringLiteral("v0.2.1"));
    QVERIFY(QFile::remove(QDir(spec->installDir()).filePath(spec->executable))); // a left-over copy: record, no program
    const QString route = QStringLiteral("/repos/stellarr-studio/kelvaroq/releases/latest");
    m_github.routes.insert(route, {200, releaseBody(QStringLiteral("v0.2.2"),
                                                    {releaseAsset(QStringLiteral("kelvaroq-engine.exe"), QUrl::fromLocalFile(m_engineNew).toString(), sha256(m_engineNew))})});
    QSignalSpy checked(&manager->updates(), &RunnerUpdate::finished);
    QVERIFY(manager->checkForUpdates());
    QVERIFY(checked.wait(15000));
    const RunnerManager::Status broken = manager->status(installId());
    QCOMPARE(broken.state, RunnerManager::State::Failed);
    QCOMPARE(broken.updateVersion, QStringLiteral("v0.2.2")); // what the repair dialog says install() will take

    Services s;
    s.settings.setFirstLaunchDone(true);
    MainWindow w(s);
    w.resize(1280, 800);
    w.show();
    QVERIFY(QTest::qWaitForWindowExposed(&w));
    w.showPage(Page::Runners);
    QApplication::processEvents();
    QWidget* card = w.findChild<QWidget*>(QStringLiteral("runner-") + installId());
    QVERIFY(card);
    auto* reinstall = card->findChild<QAbstractButton*>(QStringLiteral("install-") + installId());
    QVERIFY(reinstall && reinstall->isVisibleTo(card));
    QCOMPARE(reinstall->text(), QStringLiteral("Reinstall"));
    QTest::mouseClick(reinstall, Qt::LeftButton);
    QApplication::processEvents();
    Dialog* dialog = w.findChild<Dialog*>();
    QVERIFY(dialog && dialog->isVisible());
    const QStringList texts = shown(dialog);
    QVERIFY2(anyContains(texts, QStringLiteral("v0.2.2")), qPrintable(texts.join(QLatin1Char('|'))));
    QVERIFY2(anyContains(texts, QStringLiteral("New release")), qPrintable(texts.join(QLatin1Char('|'))));

    // a check that finds a newer release before the click refuses rather than installing what was not shown
    m_github.routes.insert(route, {200, releaseBody(QStringLiteral("v0.2.3"),
                                                    {releaseAsset(QStringLiteral("kelvaroq-engine.exe"), QUrl::fromLocalFile(m_engineNew).toString(), QString(64, QLatin1Char('5')))})});
    QSignalSpy rechecked(&s.runners.updates(), &RunnerUpdate::finished);
    QVERIFY(s.runners.checkForUpdates());
    QVERIFY(rechecked.wait(15000));
    QCOMPARE(s.runners.status(installId()).updateVersion, QStringLiteral("v0.2.3"));
    QTest::mouseClick(dialog->findChild<QAbstractButton*>(QStringLiteral("confirmInstall")), Qt::LeftButton);
    QApplication::processEvents();
    QVERIFY(dialog->isVisible());
    QVERIFY2(anyContains(shown(dialog), QStringLiteral("changed")), qPrintable(shown(dialog).join(QLatin1Char('|'))));
    QVERIFY(s.runners.busyId().isEmpty());
    QMetaObject::invokeMethod(dialog, "dismiss");
}

void TestRunnerUpdate::aCustomRunnerIsNeverOfferedAnUpstreamCommit()
{
    clearInstalledRecords();
    auto manager = freshManager();
    AppSettings settings(m_dir.filePath(QStringLiteral("custom-runner-settings.ini")));
    const QString repo = QStringLiteral("fixture/victorycustom");
    const QJsonObject source{{QStringLiteral("commit"), m_pin},
                             {QStringLiteral("tree"), QString(40, QLatin1Char('b'))},
                             {QStringLiteral("needsTables"), false}};
    settings.setCustomRunner(repo, source.toVariantMap());
    manager->setSettings(&settings);
    const auto custom = CustomRunner::victory(repo, source);
    QVERIFY(custom);
    QCOMPARE(manager->spec(custom->id)->installDir(), custom->installDir());
    QVERIFY(custom->custom);
    installedRecord(*custom, custom->pinnedVersion()); // a custom runner's record names its full commit
    QCOMPARE(manager->status(custom->id).state, RunnerManager::State::Installed);

    // a custom runner is the commit the user imported: the check never asks its repository
    m_github.routes.insert(QStringLiteral("/repos/fixture/victorycustom/commits?per_page=1"), {200, commitsBody(m_tip)});
    QVERIFY(!manager->checkForUpdates());
    QVERIFY2(m_github.asked.isEmpty(), qPrintable(m_github.asked.join(QLatin1Char('|'))));

    // and an answer cached for it (by a launcher that did ask) offers the imported commit, never that answer
    RunnerUpdate::Entry newer;
    newer.kind = RunnerUpdate::Kind::Commit;
    newer.commit = m_tip;
    manager->updates().simulateForScreenshot({{custom->id, newer}}, QDateTime::currentDateTime());
    const RunnerManager::Status st = manager->status(custom->id);
    QVERIFY(st.updateVersion.isEmpty()); // it has the imported commit already
    QVERIFY(!st.updateFromUpstream);
    QCOMPARE(st.state, RunnerManager::State::Installed);

    // the copy a pre-fix launcher updated sits at a cached commit X: it is offered the imported commit,
    // a repair rebuilds it from there, and a rebuild refuses with advice that does not point at an
    // update check that skips custom runners
    installedRecord(*custom, m_tip); // what a pre-fix launcher recorded: the upstream commit
    QVERIFY(QDir(custom->installDir()).removeRecursively()); // the program is gone: the card offers a repair
    RunnerManager second;
    second.setSettings(&settings);
    second.updates().simulateForScreenshot({{custom->id, newer}}, QDateTime::currentDateTime());
    const RunnerManager::Status left = second.status(custom->id);
    QCOMPARE(left.state, RunnerManager::State::Failed);
    QVERIFY2(left.repairVersion.isEmpty(), qPrintable(left.repairVersion));
#ifdef Q_OS_WIN
    QCOMPARE(left.updateVersion, custom->pinnedVersion()); // the imported commit, not the cached one
#else
    // a custom runner is Windows-only, so it is not pinned on this PC and has nothing to install
    QVERIFY(left.updateVersion.isEmpty());
#endif
    QVERIFY(!left.updateFromUpstream);
    QString error;
    QVERIFY(!second.relocate(custom->id, m_dir.filePath(QStringLiteral("moved-custom")), RunnerManager::Relocation::Rebuild, &error));
    QVERIFY2(error.contains(QStringLiteral("Move it instead of rebuilding")), qPrintable(error));
    QVERIFY2(!error.contains(QStringLiteral("Check for updates")), qPrintable(error));
    QVERIFY(second.busyId().isEmpty());

    // and there is no version list to pick from, nor a chosen install that would take one
    QVERIFY(!manager->updates().fetchVersions(*custom));
    RunnerUpdate::Entry other;
    other.kind = RunnerUpdate::Kind::Commit;
    other.commit = m_tip;
    error.clear();
    QVERIFY(!manager->installChosen(custom->id, other, &error));
    QVERIFY2(error.contains(QStringLiteral("stays at the commit you imported")), qPrintable(error));
    QVERIFY(manager->busyId().isEmpty());
}


void TestRunnerUpdate::thePickerListsTheNewestReleasesFirst()
{
    auto manager = freshManager();
    const RunnerSpec* spec = Runners::find(installId());
    installedRecord(*spec, QStringLiteral("v0.2.0"));
    const QString route = QStringLiteral("/repos/stellarr-studio/kelvaroq/releases?per_page=20");
    m_github.routes.insert(route, {200, releasesBody({releaseJson(QStringLiteral("v0.2.1"), QStringLiteral("kelvaroq-engine.exe"),
                                                              QUrl::fromLocalFile(m_engineNew).toString(), sha256(m_engineNew)),
                                                     releaseJson(QStringLiteral("v0.2.0-beta.2"), QStringLiteral("kelvaroq-engine.exe"),
                                                                 QUrl::fromLocalFile(m_enginePin).toString(), {}, true),
                                                     releaseJson(QStringLiteral("v0.1.9"), QStringLiteral("kelvaroq-engine.exe"),
                                                                 QUrl::fromLocalFile(m_engineBad).toString(), sha256(m_engineBad))})});
    QSignalSpy listed(&manager->updates(), &RunnerUpdate::versionsChanged);
    QVERIFY(manager->updates().fetchVersions(*spec));
    QVERIFY(listed.wait(15000));
    QTRY_VERIFY(!manager->updates().versionsFetching(installId()));

    const QList<RunnerUpdate::Entry> versions = manager->updates().versions(installId());
    QCOMPARE(versions.size(), 3);
    QCOMPARE(versions.at(0).tag, QStringLiteral("v0.2.1"));
    QVERIFY(versions.at(0).verified());
    QCOMPARE(versions.at(0).version(), QStringLiteral("v0.2.1"));
    QVERIFY(versions.at(1).prerelease);
    QCOMPARE(versions.at(2).tag, QStringLiteral("v0.1.9"));
    QCOMPARE(versions.at(2).sha256, sha256(m_engineBad));
    QVERIFY(versions.at(2).publishedAt.isValid());
    QVERIFY(manager->updates().versionsError(installId()).isEmpty());

    // the list is cached with its time, so a picker opens on it while GitHub is asked again
    {
        RunnerManager restarted;
        QCOMPARE(restarted.updates().versions(installId()).size(), 3);
        QVERIFY(restarted.updates().versionsFetchedAt(installId()).isValid());
    }

    // a failed fetch keeps the list it has and says why, quietly
    m_github.routes.insert(route, {403, "{\"message\":\"API rate limit exceeded\"}"});
    QSignalSpy again(&manager->updates(), &RunnerUpdate::versionsChanged);
    QVERIFY(manager->updates().fetchVersions(*spec));
    QVERIFY(again.wait(15000));
    QTRY_VERIFY(!manager->updates().versionsFetching(installId()));
    QCOMPARE(manager->updates().versions(installId()).size(), 3);
    QVERIFY2(manager->updates().versionsError(installId()).contains(QStringLiteral("rate limit"), Qt::CaseInsensitive),
             qPrintable(manager->updates().versionsError(installId())));
}

void TestRunnerUpdate::aChosenReleaseInstallsAndRollsBack()
{
    auto manager = freshManager();
    const RunnerSpec* spec = Runners::find(installId());
    // a copy an earlier test left, with its kept one, would be a previousVersion this test did not make
    QDir(spec->installDir()).removeRecursively();
    QDir(spec->installDir() + QStringLiteral(".old")).removeRecursively();
    QFile::remove(runnerJson(installId()));
    const QString executable = QDir(spec->installDir()).filePath(spec->executable);
    QSignalSpy installed(&*manager, &RunnerManager::installFinished);
    QVERIFY(manager->install(installId()));
    QVERIFY(installed.wait(30000));
    QVERIFY2(installed.first().at(1).toBool(), qPrintable(installed.first().at(2).toString()));
    QCOMPARE(manager->status(installId()).installedVersion, QStringLiteral("v0.2.0"));
    QVERIFY(manager->status(installId()).previousVersion.isEmpty());

    // a version picked on purpose, older than the pin: it installs as it was listed, not the pin again
    RunnerUpdate::Entry older;
    older.kind = RunnerUpdate::Kind::Release;
    older.tag = QStringLiteral("v0.1.9");
    older.assetName = QStringLiteral("kelvaroq-engine.exe");
    older.assetUrl = QUrl::fromLocalFile(m_engineBad).toString();
    older.sha256 = sha256(m_engineBad);
    QSignalSpy chosen(&*manager, &RunnerManager::installFinished);
    QString error;
    QVERIFY2(manager->installChosen(installId(), older, &error), qPrintable(error));
    QVERIFY(chosen.wait(30000));
    QVERIFY2(chosen.first().at(1).toBool(), qPrintable(chosen.first().at(2).toString()));
    RunnerManager::Status st = manager->status(installId());
    QCOMPARE(st.installedVersion, QStringLiteral("v0.1.9"));
    QCOMPARE(st.previousVersion, QStringLiteral("v0.2.0"));
    QCOMPARE(readAll(executable), QByteArray("not what the digest says\n"));

    // roll back: the copy from before the chosen install comes back, and the two swap places
    QVERIFY2(manager->rollback(installId(), &error), qPrintable(error));
    st = manager->status(installId());
    QCOMPARE(st.installedVersion, QStringLiteral("v0.2.0"));
    QCOMPARE(st.previousVersion, QStringLiteral("v0.1.9"));
    QCOMPARE(readAll(executable), QByteArray("pin build\n"));
    QVERIFY2(manager->rollback(installId(), &error), qPrintable(error));
    QCOMPARE(manager->status(installId()).installedVersion, QStringLiteral("v0.1.9"));
    QCOMPARE(readAll(executable), QByteArray("not what the digest says\n"));

    // a failed chosen install changes nothing: the working copy and its rollback stay
    RunnerUpdate::Entry broken = older;
    broken.tag = QStringLiteral("v0.1.8");
    broken.sha256 = sha256(m_enginePin); // the digest is for other bytes than the download
    QSignalSpy failed(&*manager, &RunnerManager::installFinished);
    QVERIFY(manager->installChosen(installId(), broken, &error));
    QVERIFY(failed.wait(30000));
    QCOMPARE(failed.first().at(1).toBool(), false);
    st = manager->status(installId());
    QCOMPARE(st.installedVersion, QStringLiteral("v0.1.9"));
    QCOMPARE(st.previousVersion, QStringLiteral("v0.2.0"));
    QCOMPARE(readAll(executable), QByteArray("not what the digest says\n"));
}

void TestRunnerUpdate::aSourcePickerListsTagsAndCommits()
{
    if (!m_haveGit)
        QSKIP("git is not installed");
    auto manager = freshManager();
    const RunnerSpec* spec = Runners::find(sourceId());
    m_github.routes.insert(QStringLiteral("/repos/Mars/VIctory/commits?per_page=20"), {200, commitsBody({m_tip, m_pin})});
    m_github.routes.insert(QStringLiteral("/repos/Mars/VIctory/tags?per_page=20"), {200, tagsBody({{QStringLiteral("v0.9.0"), m_tip}})});
    QSignalSpy listed(&manager->updates(), &RunnerUpdate::versionsChanged);
    QVERIFY(manager->updates().fetchVersions(*spec));
    QVERIFY(listed.wait(15000));
    QTRY_VERIFY(!manager->updates().versionsFetching(sourceId()));

    const QList<RunnerUpdate::Entry> versions = manager->updates().versions(sourceId());
    QCOMPARE(versions.size(), 2);
    QCOMPARE(versions.at(0).commit, m_tip);
    QCOMPARE(versions.at(0).tag, QStringLiteral("v0.9.0")); // the tag that names that commit
    QCOMPARE(versions.at(0).version(), QStringLiteral("commit ") + m_tip.left(7));
    QCOMPARE(versions.at(1).commit, m_pin);
    QVERIFY(versions.at(1).tag.isEmpty());
    QVERIFY(versions.at(1).verified());
    // the picker compares what it shows: "commit 1a2b3c4" against the bare sha in the record
    QCOMPARE(RunnerUi::versionLabel(*spec, versions.at(0).version()), RunnerUi::versionLabel(*spec, m_tip.left(7)));
    QCOMPARE(RunnerUi::versionLabel(*spec, versions.at(1).version()), RunnerUi::versionLabel(*spec, m_pin.left(7)));

    // picking an older commit builds it instead of the tip the update check found
    QSignalSpy installed(&*manager, &RunnerManager::installFinished);
    QVERIFY(manager->install(sourceId()));
    QVERIFY(installed.wait(60000));
    QVERIFY2(installed.first().at(1).toBool(), qPrintable(installed.first().at(2).toString()));
    QCOMPARE(manager->status(sourceId()).installedVersion, m_pin.left(7));
    RunnerUpdate::Entry tip;
    tip.kind = RunnerUpdate::Kind::Commit;
    tip.commit = m_tip;
    QString error;
    QSignalSpy built(&*manager, &RunnerManager::installFinished);
    QVERIFY2(manager->installChosen(sourceId(), tip, &error), qPrintable(error));
    QVERIFY(built.wait(60000));
    QVERIFY2(built.first().at(1).toBool(), qPrintable(built.first().at(2).toString()));
    RunnerManager::Status st = manager->status(sourceId());
    QCOMPARE(st.installedVersion, m_tip.left(7));
    QCOMPARE(st.previousVersion, m_pin.left(7));
    QVERIFY2(manager->rollback(sourceId(), &error), qPrintable(error));
    QCOMPARE(manager->status(sourceId()).installedVersion, m_pin.left(7));
}

void TestRunnerUpdate::aRepairKeepsTheInstalledRelease()
{
    auto manager = freshManager();
    const RunnerSpec* spec = Runners::find(installId());
    installedRecord(*spec, QStringLiteral("v0.2.2"));
    const QString route = QStringLiteral("/repos/stellarr-studio/kelvaroq/releases/latest");
    m_github.routes.insert(route, {200, releaseBody(QStringLiteral("v0.2.2"),
                                                    {releaseAsset(QStringLiteral("kelvaroq-engine.exe"), QUrl::fromLocalFile(m_engineNew).toString(), sha256(m_engineNew))})});
    QSignalSpy checked(&manager->updates(), &RunnerUpdate::finished);
    QVERIFY(manager->checkForUpdates());
    QVERIFY(checked.wait(15000));
    QCOMPARE(manager->updates().entry(installId()).tag, QStringLiteral("v0.2.2"));

    // its program is gone: a left-over copy at an upstream release, newer than the pin
    QVERIFY(QFile::remove(QDir(spec->installDir()).filePath(spec->executable)));
    const RunnerManager::Status broken = manager->status(installId());
    QCOMPARE(broken.state, RunnerManager::State::Failed);
    QVERIFY(broken.updateVersion.isEmpty());
    QCOMPARE(broken.repairVersion, QStringLiteral("v0.2.2"));

    Services s;
    s.settings.setFirstLaunchDone(true);
    MainWindow w(s);
    w.resize(1280, 800);
    w.show();
    QVERIFY(QTest::qWaitForWindowExposed(&w));
    w.showPage(Page::Runners);
    QApplication::processEvents();
    QWidget* card = w.findChild<QWidget*>(QStringLiteral("runner-") + installId());
    QVERIFY(card);
    auto* reinstall = card->findChild<QAbstractButton*>(QStringLiteral("install-") + installId());
    QVERIFY(reinstall && reinstall->isVisibleTo(card));
    QTest::mouseClick(reinstall, Qt::LeftButton);
    QApplication::processEvents();
    Dialog* dialog = w.findChild<Dialog*>();
    QVERIFY(dialog && dialog->isVisible());
    const QStringList texts = shown(dialog);
    QVERIFY2(anyContains(texts, QStringLiteral("Installed release")), qPrintable(texts.join(QLatin1Char('|'))));
    QVERIFY2(anyContains(texts, QStringLiteral("v0.2.2")), qPrintable(texts.join(QLatin1Char('|'))));
    QSignalSpy repaired(&s.runners, &RunnerManager::installFinished);
    auto* repair = dialog->findChild<QAbstractButton*>(QStringLiteral("confirmInstall"));
    QVERIFY(settledUnder(repair));
    QTest::mouseClick(repair, Qt::LeftButton);
    QVERIFY(repaired.wait(30000));
    QVERIFY2(repaired.first().at(1).toBool(), qPrintable(repaired.first().at(2).toString()));
    const RunnerManager::Status st = s.runners.status(installId());
    QCOMPARE(st.installedVersion, QStringLiteral("v0.2.2")); // the release it had, not the older pin
    QCOMPARE(st.state, RunnerManager::State::Installed);
    QVERIFY(QFileInfo::exists(st.executable));
}

// VIctory-SandBar names each release's zip for its version and commit (VIctory-SandBar-<version>-<commit>.zip)
// and publishes a .sha256 beside it: the check takes the zip of the newer release, with its digest.
void TestRunnerUpdate::aReleaseNamedForItsVersionAndCommitIsFollowed()
{
    auto manager = freshManager();
    const RunnerSpec* spec = Runners::find(QStringLiteral("sandbar"));
    QVERIFY(spec);
    // the compiled pin moves with every release (pin_runners.py), so the newer one here is far past any
    const QString pinned = spec->pinnedVersion();
    installedRecord(*spec, pinned);
    const QString zip = QStringLiteral("VIctory-SandBar-99.0.0-1a2b3c4d.zip");
    const QString base = QStringLiteral("https://github.com/SandBar-developer/VIctory-SandBar/releases/download/v99.0.0/");
    m_github.routes.insert(QStringLiteral("/repos/SandBar-developer/VIctory-SandBar/releases/latest"),
                           {200, releaseBody(QStringLiteral("v99.0.0"), {releaseAsset(QStringLiteral("VIctory-SandBar-99.0.0-1a2b3c4d.sha256"), base + QStringLiteral("VIctory-SandBar-99.0.0-1a2b3c4d.sha256"),
                                                                                      QString(64, QLatin1Char('1'))),
                                                                         releaseAsset(zip, base + zip, QString(64, QLatin1Char('d')))})});
    QSignalSpy done(&manager->updates(), &RunnerUpdate::finished);
    QVERIFY(manager->checkForUpdates());
    QVERIFY(done.wait(15000));

    const RunnerManager::Status st = manager->status(QStringLiteral("sandbar"));
    QCOMPARE(st.state, RunnerManager::State::UpdateAvailable);
    QCOMPARE(st.updateVersion, QStringLiteral("v99.0.0"));
    QVERIFY(st.updateVerified);
    const RunnerUpdate::Entry entry = manager->updates().entry(QStringLiteral("sandbar"));
    QCOMPARE(entry.assetName, zip);
    QCOMPARE(entry.assetUrl, base + zip);
    QCOMPARE(entry.sha256, QString(64, QLatin1Char('d')));
    // a fresh install still takes the compiled pin
    QCOMPARE(spec->pinnedVersion(), pinned);
    clearInstalledRecords();
}

// A runner whose repository is on a Gitea or Forgejo forge is asked at <forge>/api/v1, in that API's
// terms (limit, not per_page), never at GitHub's; its release assets publish no digest, so an update
// from there is unverified, while a commit is its own check.
void TestRunnerUpdate::aGiteaForgeIsAskedAtItsOwnApi()
{
    freshManager();
    RunnerSpec release;
    release.id = QStringLiteral("forge-release");
    release.forge = m_github.base() + QLatin1Char('/');
    release.repo = QStringLiteral("github/owner--fork");
    release.install = RunnerSpec::Install::ReleaseAsset;
    release.releaseTag = QStringLiteral("v1.0.0");
    release.assetName = QStringLiteral("fork-1.0.0-win64.zip");
    RunnerSpec source;
    source.id = QStringLiteral("forge-source");
    source.forge = m_github.base();
    source.repo = QStringLiteral("github/owner--source");
    source.install = RunnerSpec::Install::BuildFromSource;
    source.commit = QString(40, QLatin1Char('a'));
    const QString tip = QString(40, QLatin1Char('b'));
    const QString url = m_github.base() + QStringLiteral("/github/owner--fork/releases/download/v1.1.0/fork-1.1.0-win64.zip");
    m_github.routes.insert(QStringLiteral("/api/v1/repos/github/owner--fork/releases/latest"),
                           {200, QJsonDocument(giteaRelease(QStringLiteral("v1.1.0"), QStringLiteral("fork-1.1.0-win64.zip"), url)).toJson()});
    m_github.routes.insert(QStringLiteral("/api/v1/repos/github/owner--source/commits?limit=1&stat=false&verification=false&files=false"), {200, giteaCommits({tip})});

    RunnerUpdate updates;
    QSignalSpy done(&updates, &RunnerUpdate::finished);
    QVERIFY(updates.check({&release, &source}));
    QVERIFY(done.wait(15000));
    QVERIFY2(done.first().at(0).toBool(), qPrintable(done.first().at(1).toString()));
    QCOMPARE(m_github.asked.size(), 2);
    for (const QString& path : std::as_const(m_github.asked))
        QVERIFY2(path.startsWith(QLatin1String("/api/v1/repos/github/")), qPrintable(path));

    const RunnerUpdate::Entry offered = updates.entry(release.id);
    QCOMPARE(offered.kind, RunnerUpdate::Kind::Release);
    QCOMPARE(offered.version(), QStringLiteral("v1.1.0"));
    QCOMPARE(offered.assetUrl, url);
    QVERIFY(offered.sha256.isEmpty());
    QVERIFY(!offered.verified());
    QVERIFY(offered.isNewerThan(release.releaseTag));
    const RunnerUpdate::Entry commit = updates.entry(source.id);
    QCOMPARE(commit.commit, tip);
    QVERIFY(commit.verified());
    QVERIFY(commit.publishedAt.isValid());

    // a refusal names the forge, not GitHub
    m_github.routes.insert(QStringLiteral("/api/v1/repos/github/owner--fork/releases/latest"), {500, "{}"});
    QSignalSpy failed(&updates, &RunnerUpdate::finished);
    QVERIFY(updates.check({&release}));
    QVERIFY(failed.wait(15000));
    QVERIFY(!failed.first().at(0).toBool());
    QCOMPARE(updates.quietError(), QStringLiteral("127.0.0.1 answered 500"));
    QCOMPARE(updates.entry(release.id).version(), QStringLiteral("v1.1.0")); // the previous answer is kept
    QFile::remove(updates.cachePath());
}

void TestRunnerUpdate::aGiteaForgeListsVersions()
{
    freshManager();
    RunnerSpec release;
    release.id = QStringLiteral("forge-release");
    release.forge = m_github.base();
    release.repo = QStringLiteral("github/owner--fork");
    release.install = RunnerSpec::Install::ReleaseAsset;
    release.releaseTag = QStringLiteral("v1.0.0");
    release.assetName = QStringLiteral("fork-1.0.0-win64.zip");
    const QString download = m_github.base() + QStringLiteral("/github/owner--fork/releases/download/%1/fork-%2-win64.zip");
    m_github.routes.insert(QStringLiteral("/api/v1/repos/github/owner--fork/releases?limit=20"),
                           {200, releasesBody({giteaRelease(QStringLiteral("v1.1.0"), QStringLiteral("fork-1.1.0-win64.zip"), download.arg(QStringLiteral("v1.1.0"), QStringLiteral("1.1.0"))),
                                               giteaRelease(QStringLiteral("v1.0.0"), QStringLiteral("fork-1.0.0-win64.zip"), download.arg(QStringLiteral("v1.0.0"), QStringLiteral("1.0.0")))})});
    RunnerSpec source;
    source.id = QStringLiteral("forge-source");
    source.forge = m_github.base();
    source.repo = QStringLiteral("github/owner--source");
    source.install = RunnerSpec::Install::BuildFromSource;
    source.commit = QString(40, QLatin1Char('a'));
    const QString tip = QString(40, QLatin1Char('b'));
    m_github.routes.insert(QStringLiteral("/api/v1/repos/github/owner--source/commits?limit=20&stat=false&verification=false&files=false"),
                           {200, giteaCommits({tip, source.commit})});
    const QJsonObject tag{{QStringLiteral("name"), QStringLiteral("v2.0.0")},
                          {QStringLiteral("id"), tip},
                          {QStringLiteral("commit"), QJsonObject{{QStringLiteral("url"), m_github.base()}, {QStringLiteral("sha"), tip}, {QStringLiteral("created"), QStringLiteral("2026-11-30T22:33:09-06:00")}}}};
    m_github.routes.insert(QStringLiteral("/api/v1/repos/github/owner--source/tags?limit=20"), {200, QJsonDocument(QJsonArray{tag}).toJson()});

    RunnerUpdate updates;
    QVERIFY(updates.fetchVersions(release));
    QVERIFY(updates.fetchVersions(source));
    QTRY_VERIFY_WITH_TIMEOUT(!updates.versionsFetching(release.id) && !updates.versionsFetching(source.id), 15000);
    QVERIFY2(updates.versionsError(release.id).isEmpty(), qPrintable(updates.versionsError(release.id)));
    QVERIFY2(updates.versionsError(source.id).isEmpty(), qPrintable(updates.versionsError(source.id)));

    const QList<RunnerUpdate::Entry> releases = updates.versions(release.id);
    QCOMPARE(releases.size(), 2);
    QCOMPARE(releases.at(0).tag, QStringLiteral("v1.1.0"));
    QCOMPARE(releases.at(0).assetUrl, download.arg(QStringLiteral("v1.1.0"), QStringLiteral("1.1.0")));
    QVERIFY(!releases.at(0).verified());
    const QList<RunnerUpdate::Entry> commits = updates.versions(source.id);
    QCOMPARE(commits.size(), 2);
    QCOMPARE(commits.at(0).commit, tip);
    QCOMPARE(commits.at(0).tag, QStringLiteral("v2.0.0"));
    QCOMPARE(commits.at(1).commit, source.commit);
    for (const QString& path : std::as_const(m_github.asked))
        QVERIFY2(path.startsWith(QLatin1String("/api/v1/repos/github/")), qPrintable(path));
    QFile::remove(updates.cachePath());
}

// A runner's own forge refusing (a DMCA block's 451, a 5xx, a 404) hands the check to its mirrors in
// order: the first that answers is the answer, and the entry names it. 404 everywhere is "no releases".
void TestRunnerUpdate::aRefusingForgeHandsTheCheckToItsMirrors()
{
    freshManager();
    RunnerSpec release;
    release.id = QStringLiteral("mirrored-release");
    release.forge = m_github.base();
    release.repo = QStringLiteral("github/owner--blocked");
    release.install = RunnerSpec::Install::ReleaseAsset;
    release.releaseTag = QStringLiteral("v1.0.0");
    release.assetName = QStringLiteral("fork-1.0.0-win64.zip");
    release.mirrors = {RunnerSpec::Mirror{m_github.base(), QStringLiteral("github/owner--down"), {}},
                       RunnerSpec::Mirror{m_github.base(), QStringLiteral("github/owner--copy"), {}}};
    const QString blocked = QStringLiteral("/api/v1/repos/github/owner--blocked/releases/latest");
    const QString down = QStringLiteral("/api/v1/repos/github/owner--down/releases/latest");
    const QString copy = QStringLiteral("/api/v1/repos/github/owner--copy/releases/latest");
    const QString url = m_github.base() + QStringLiteral("/github/owner--copy/releases/download/v1.1.0/fork-1.1.0-win64.zip");
    m_github.routes.insert(down, {502, "{}"});
    m_github.routes.insert(copy, {200, QJsonDocument(giteaRelease(QStringLiteral("v1.1.0"), QStringLiteral("fork-1.1.0-win64.zip"), url)).toJson()});
    RunnerUpdate updates;
    for (const int status : {451, 503, 404}) {
        m_github.asked.clear();
        m_github.routes.insert(blocked, {status, "{}"});
        QSignalSpy done(&updates, &RunnerUpdate::finished);
        QVERIFY(updates.check({&release}));
        QVERIFY(done.wait(15000));
        QVERIFY2(done.first().at(0).toBool(), qPrintable(done.first().at(1).toString()));
        QCOMPARE(m_github.asked, (QStringList{blocked, down, copy}));
        const RunnerUpdate::Entry offered = updates.entry(release.id);
        QCOMPARE(offered.version(), QStringLiteral("v1.1.0"));
        QCOMPARE(offered.assetUrl, url);
        QCOMPARE(offered.from, release.homes().at(2).sourceLabel());
        QVERIFY(!offered.verified());
    }

    // the forge answering is the answer: no mirror is asked, and the entry names none
    m_github.asked.clear();
    m_github.routes.insert(blocked, {200, QJsonDocument(giteaRelease(QStringLiteral("v1.2.0"), QStringLiteral("fork-1.2.0-win64.zip"), url)).toJson()});
    QSignalSpy answered(&updates, &RunnerUpdate::finished);
    QVERIFY(updates.check({&release}));
    QVERIFY(answered.wait(15000));
    QCOMPARE(m_github.asked, QStringList{blocked});
    QCOMPARE(updates.entry(release.id).version(), QStringLiteral("v1.2.0"));
    QVERIFY(updates.entry(release.id).from.isEmpty());

    // every home failing keeps the previous answer and names the first refusal, quietly
    m_github.routes.insert(blocked, {451, "{}"});
    m_github.routes.insert(copy, {500, "{}"});
    QSignalSpy failed(&updates, &RunnerUpdate::finished);
    QVERIFY(updates.check({&release}));
    QVERIFY(failed.wait(15000));
    QVERIFY(!failed.first().at(0).toBool());
    QCOMPARE(updates.quietError(), QStringLiteral("127.0.0.1 answered 451"));
    QCOMPARE(updates.entry(release.id).version(), QStringLiteral("v1.2.0"));

    // no releases anywhere is an answer, not a failure
    m_github.routes.insert(blocked, {404, "{}"});
    m_github.routes.insert(down, {404, "{}"});
    m_github.routes.insert(copy, {404, "{}"});
    QSignalSpy none(&updates, &RunnerUpdate::finished);
    QVERIFY(updates.check({&release}));
    QVERIFY(none.wait(15000));
    QVERIFY(none.first().at(0).toBool());
    QVERIFY(updates.entry(release.id).version().isEmpty());
    QFile::remove(updates.cachePath());
}

void TestRunnerUpdate::aRefusingForgeHandsTheVersionListToItsMirrors()
{
    freshManager();
    RunnerSpec source;
    source.id = QStringLiteral("mirrored-source");
    source.forge = m_github.base();
    source.repo = QStringLiteral("github/owner--blocked");
    source.install = RunnerSpec::Install::BuildFromSource;
    source.commit = QString(40, QLatin1Char('a'));
    source.mirrors = {RunnerSpec::Mirror{m_github.base(), QStringLiteral("github/owner--copy"), {}}};
    const QString tip = QString(40, QLatin1Char('b'));
    // the forge lists its tags but refuses its commits: both lists come from the mirror
    m_github.routes.insert(QStringLiteral("/api/v1/repos/github/owner--blocked/tags?limit=20"), {200, "[]"});
    m_github.routes.insert(QStringLiteral("/api/v1/repos/github/owner--blocked/commits?limit=20&stat=false&verification=false&files=false"), {451, "{}"});
    m_github.routes.insert(QStringLiteral("/api/v1/repos/github/owner--copy/tags?limit=20"), {200, "[]"});
    m_github.routes.insert(QStringLiteral("/api/v1/repos/github/owner--copy/commits?limit=20&stat=false&verification=false&files=false"),
                           {200, giteaCommits({tip, source.commit})});
    RunnerUpdate updates;
    QVERIFY(updates.fetchVersions(source));
    QTRY_VERIFY_WITH_TIMEOUT(!updates.versionsFetching(source.id), 15000);
    QVERIFY2(updates.versionsError(source.id).isEmpty(), qPrintable(updates.versionsError(source.id)));
    const QList<RunnerUpdate::Entry> commits = updates.versions(source.id);
    QCOMPARE(commits.size(), 2);
    QCOMPARE(commits.at(0).commit, tip);
    QCOMPARE(commits.at(0).from, source.homes().at(1).sourceLabel());
    QVERIFY(!commits.at(0).verified()); // a mirror could list a commit its source never had

    // no home lists them: the forge's refusal is the reason
    m_github.routes.insert(QStringLiteral("/api/v1/repos/github/owner--copy/commits?limit=20&stat=false&verification=false&files=false"), {503, "{}"});
    QVERIFY(updates.fetchVersions(source));
    QTRY_VERIFY_WITH_TIMEOUT(!updates.versionsFetching(source.id), 15000);
    QCOMPARE(updates.versionsError(source.id), QStringLiteral("127.0.0.1 answered 451"));
    QCOMPARE(updates.versions(source.id).size(), 2); // the previous list is kept
    QFile::remove(updates.cachePath());
}

// A mirror serves pins but never sets one: a digest it publishes is its own word, so what it offers is
// unverified; a copy's newest commit may be older than the pin, so commits come only from the runner's
// own home; and an answer naming a download that is not https offers nothing.
void TestRunnerUpdate::aMirrorNeverSetsAPin()
{
    freshManager();
    RunnerSpec release;
    release.id = QStringLiteral("mirror-pin-release");
    release.forge = m_github.base();
    release.repo = QStringLiteral("github/owner--fresh");
    release.install = RunnerSpec::Install::ReleaseAsset;
    release.releaseTag = QStringLiteral("v1.0.0");
    release.assetName = QStringLiteral("fork-1.0.0-win64.zip");
    release.mirrors = {RunnerSpec::Mirror{m_github.base(), QStringLiteral("github/owner--copy"), {}}};
    const QString url = m_github.base() + QStringLiteral("/github/owner--copy/releases/download/v1.1.0/fork-1.1.0-win64.zip");
    QJsonObject signed_ = giteaRelease(QStringLiteral("v1.1.0"), QStringLiteral("fork-1.1.0-win64.zip"), url);
    QJsonArray assets = signed_.value(QStringLiteral("assets")).toArray();
    QJsonObject asset = assets.first().toObject();
    asset.insert(QStringLiteral("digest"), QStringLiteral("sha256:") + QString(64, QLatin1Char('c')));
    assets.replace(0, asset);
    signed_.insert(QStringLiteral("assets"), assets);
    m_github.routes.insert(QStringLiteral("/api/v1/repos/github/owner--fresh/releases/latest"), {404, "{}"});
    m_github.routes.insert(QStringLiteral("/api/v1/repos/github/owner--copy/releases/latest"), {200, QJsonDocument(signed_).toJson()});
    RunnerUpdate updates;
    QSignalSpy done(&updates, &RunnerUpdate::finished);
    QVERIFY(updates.check({&release}));
    QVERIFY(done.wait(15000));
    QCOMPARE(updates.entry(release.id).version(), QStringLiteral("v1.1.0"));
    QVERIFY(updates.entry(release.id).sha256.isEmpty());
    QVERIFY(!updates.entry(release.id).verified());

    // the version list moves on past a home with no releases yet, and the copy's entries are unverified too
    m_github.routes.insert(QStringLiteral("/api/v1/repos/github/owner--fresh/releases?limit=20"), {200, "[]"});
    m_github.routes.insert(QStringLiteral("/api/v1/repos/github/owner--copy/releases?limit=20"), {200, QJsonDocument(QJsonArray{signed_}).toJson()});
    QVERIFY(updates.fetchVersions(release));
    QTRY_VERIFY_WITH_TIMEOUT(!updates.versionsFetching(release.id), 15000);
    QVERIFY2(updates.versionsError(release.id).isEmpty(), qPrintable(updates.versionsError(release.id)));
    QCOMPARE(updates.versions(release.id).size(), 1);
    QCOMPARE(updates.versions(release.id).first().from, release.homes().at(1).sourceLabel());
    QVERIFY(!updates.versions(release.id).first().verified());
    // no home with releases, one failing: an empty list, not the failure
    m_github.routes.insert(QStringLiteral("/api/v1/repos/github/owner--copy/releases?limit=20"), {503, "{}"});
    QVERIFY(updates.fetchVersions(release));
    QTRY_VERIFY_WITH_TIMEOUT(!updates.versionsFetching(release.id), 15000);
    QVERIFY2(updates.versionsError(release.id).isEmpty(), qPrintable(updates.versionsError(release.id)));
    QVERIFY(updates.versions(release.id).isEmpty());

    // a copy with nothing to install does not hide that the forge failed: the check fails quietly
    m_github.routes.insert(QStringLiteral("/api/v1/repos/github/owner--fresh/releases/latest"), {503, "{}"});
    m_github.routes.insert(QStringLiteral("/api/v1/repos/github/owner--copy/releases/latest"),
                           {200, QJsonDocument(giteaRelease(QStringLiteral("v1.2.0"), QStringLiteral("notes.txt"), url)).toJson()});
    QSignalSpy assetless(&updates, &RunnerUpdate::finished);
    QVERIFY(updates.check({&release}));
    QVERIFY(assetless.wait(15000));
    QVERIFY(!assetless.first().at(0).toBool());
    QCOMPARE(updates.quietError(), QStringLiteral("127.0.0.1 answered 503"));
    QCOMPARE(updates.entry(release.id).version(), QStringLiteral("v1.1.0")); // the previous answer stays

    // a download that is not https (nor plain http to this PC) is no update
    asset.insert(QStringLiteral("browser_download_url"), QStringLiteral("http://example.com/fork-1.1.0-win64.zip"));
    assets.replace(0, asset);
    signed_.insert(QStringLiteral("assets"), assets);
    m_github.routes.insert(QStringLiteral("/api/v1/repos/github/owner--fresh/releases/latest"), {200, QJsonDocument(signed_).toJson()});
    QSignalSpy plain(&updates, &RunnerUpdate::finished);
    QVERIFY(updates.check({&release}));
    QVERIFY(plain.wait(15000));
    QVERIFY(updates.entry(release.id).version().isEmpty());

    // a source runner whose forge refuses is not asked of its mirror
    RunnerSpec source = release;
    source.id = QStringLiteral("mirror-pin-source");
    source.install = RunnerSpec::Install::BuildFromSource;
    source.commit = QString(40, QLatin1Char('a'));
    m_github.routes.insert(QStringLiteral("/api/v1/repos/github/owner--fresh/commits?limit=1&stat=false&verification=false&files=false"), {451, "{}"});
    m_github.routes.insert(QStringLiteral("/api/v1/repos/github/owner--copy/commits?limit=1&stat=false&verification=false&files=false"),
                           {200, giteaCommits({QString(40, QLatin1Char('d'))})});
    m_github.asked.clear();
    QSignalSpy commits(&updates, &RunnerUpdate::finished);
    QVERIFY(updates.check({&source}));
    QVERIFY(commits.wait(15000));
    QCOMPARE(m_github.asked, QStringList{QStringLiteral("/api/v1/repos/github/owner--fresh/commits?limit=1&stat=false&verification=false&files=false")});
    QVERIFY(updates.entry(source.id).version().isEmpty());
    QFile::remove(updates.cachePath());
}

void TestRunnerUpdate::theCardNamesTheMirrorACopyCameFrom()
{
    freshManager();
    Services s;
    s.settings.setFirstLaunchDone(true);
    const RunnerSpec* spec = Runners::find(installId());
    installedRecord(*spec, QStringLiteral("v0.2.0"));
    const auto recordFrom = [this, spec](const QString& source) {
        QFile f(runnerJson(spec->id));
        QVERIFY(f.open(QIODevice::ReadOnly));
        QJsonObject record = QJsonDocument::fromJson(f.readAll()).object();
        f.close();
        record.insert(QStringLiteral("source"), source);
        writeFile(runnerJson(spec->id), QJsonDocument(record).toJson());
    };
    // a record an older launcher wrote names the mirror by its host; the card names it as people know it
    recordFrom(QStringLiteral("git.gtahub.st/github/owner--kelvaroq"));
    QCOMPARE(s.runners.status(installId()).installedFrom, QStringLiteral("community mirror: github/owner--kelvaroq"));
    MainWindow w(s);
    w.resize(1280, 800);
    w.show();
    QVERIFY(QTest::qWaitForWindowExposed(&w));
    w.showPage(Page::Runners);
    QApplication::processEvents();
    auto* mirror = w.findChild<QLabel*>(QStringLiteral("runnerMirror-") + installId());
    QVERIFY(mirror);
    QTRY_VERIFY(mirror->isVisible());
    QVERIFY2(mirror->text().startsWith(QStringLiteral("community mirror: github/owner--kelvaroq")), qPrintable(mirror->text()));

    // a copy its own forge served names no mirror
    recordFrom(spec->sourceLabel());
    emit s.runners.changed(installId());
    QTRY_VERIFY(!mirror->isVisible());
}

QTEST_MAIN(TestRunnerUpdate)
#include "tst_runnerupdate.moc"
