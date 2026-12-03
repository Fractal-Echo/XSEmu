#include "CustomRunnerDialog.h"

#include "app/Services.h"
#include "core/CustomRunner.h"
#include "widgets/Button.h"
#include "widgets/Dialog.h"
#include "widgets/Text.h"

#include <QDir>
#include <QFile>
#include <QFileDialog>
#include <QJsonDocument>
#include <QLineEdit>
#include <QNetworkAccessManager>
#include <QNetworkReply>
#include <QVBoxLayout>

#include <functional>
#include <memory>

namespace {

constexpr qsizetype kGithubResponseLimit = 2 * 1024 * 1024;

class CustomRunnerDialog : public Dialog {
public:
    CustomRunnerDialog(QWidget* window, Services& services)
        : Dialog(window, 560)
        , m_services(services)
        , m_network(new QNetworkAccessManager(this))
        , m_url(new QLineEdit)
        , m_descLabel(new Label(QStringLiteral("Description"), Label::Style::Small, Theme::Role::Text2))
        , m_desc(new QLineEdit)
        , m_status(new Label({}, Label::Style::Small, Theme::Role::Text2))
        , m_action(new Button(QStringLiteral("Check repository"), Button::Variant::Primary, Button::Size::Small))
    {
        setObjectName(QStringLiteral("customRunnerDialog"));
        setTitle(QStringLiteral("Add custom runner"));
        auto* hint = new Label(QStringLiteral("Paste the URL of a public GitHub repository with the community runtime's Rust workspace layout, or build from a folder on this PC."),
                               Label::Style::Small, Theme::Role::Text2);
        hint->setWordWrap(true);
        body()->addWidget(hint);
        body()->addSpacing(12);
        m_url->setObjectName(QStringLiteral("customRunnerUrl"));
        m_url->setAccessibleName(QStringLiteral("GitHub repository URL or local folder"));
        m_url->setPlaceholderText(QStringLiteral("https://github.com/owner/repository or C:\\Games\\my-runner"));
        m_url->setProperty("framed", true);
        m_url->setMaxLength(260);
        body()->addWidget(m_url);
        auto* local = new Button(QStringLiteral("Use local folder…"), Button::Variant::Secondary, Button::Size::Small);
        local->setObjectName(QStringLiteral("customRunnerLocal"));
        body()->addWidget(local);
        connect(local, &Button::clicked, this, [this] {
            const QString dir = QFileDialog::getExistingDirectory(this, QStringLiteral("Pick a community-runtime source folder"));
            if (dir.isEmpty())
                return;
            m_url->setText(QDir::toNativeSeparators(dir));
            inspectLocal();
        });
        body()->addSpacing(12);
        m_descLabel->setWordWrap(true);
        body()->addWidget(m_descLabel);
        m_desc->setObjectName(QStringLiteral("customRunnerDescription"));
        m_desc->setAccessibleName(QStringLiteral("Runner description"));
        m_desc->setPlaceholderText(QStringLiteral("What this build is (optional)"));
        m_desc->setProperty("framed", true);
        m_desc->setMaxLength(CustomRunner::kLocalSummaryMaxLength);
        body()->addWidget(m_desc);
        m_descLabel->hide();
        m_desc->hide();
        m_status->setObjectName(QStringLiteral("customRunnerStatus"));
        m_status->setTextFormat(Qt::PlainText);
        m_status->setTextInteractionFlags(Qt::TextSelectableByMouse);
        m_status->setWordWrap(true);
        body()->addWidget(m_status);
        m_action->setObjectName(QStringLiteral("customRunnerAction"));
        m_action->setEnabled(false);
        auto* cancel = new Button(QStringLiteral("Cancel"), Button::Variant::Secondary, Button::Size::Small);
        connect(cancel, &Button::clicked, this, &Dialog::dismiss);
        addButton(cancel);
        addButton(m_action);
        connect(m_url, &QLineEdit::textChanged, this, [this] {
            ++m_inspectGeneration;
            m_source = {};
            m_localDir = {};
            m_descLabel->hide();
            m_desc->hide();
            m_action->setText(QStringLiteral("Check repository"));
            m_action->setEnabled(!m_url->text().trimmed().isEmpty());
            m_status->clear();
        });
        connect(m_url, &QLineEdit::returnPressed, this, [this] {
            if (!m_url->isReadOnly() && m_source.isEmpty()) {
                if (!CustomRunner::localDir(m_url->text()).isEmpty())
                    inspectLocal();
                else
                    inspect();
            }
        });
        connect(m_action, &Button::clicked, this, [this] {
            if (m_source.isEmpty()) {
                if (!CustomRunner::localDir(m_url->text()).isEmpty())
                    inspectLocal();
                else
                    inspect();
                return;
            }
            QString error;
            bool ok = false;
            if (!m_localDir.isEmpty()) {
                m_source.insert(QStringLiteral("summary"), m_desc->text().trimmed());
                ok = m_services.runners.buildCustomLocal(m_localName, m_localDir, m_source, &error);
            } else
                ok = m_services.runners.buildCustom(m_repo, m_source, &error);
            if (ok)
                dismiss();
            else
                m_status->setText(error);
        });
    }

private:
    void failed(const QString& message)
    {
        m_url->setReadOnly(false);
        m_action->setEnabled(true);
        m_status->setText(message);
    }

    // onError, when given, replaces the failure text; it gets the HTTP status (0 for a network error)
    void request(const QString& suffix, std::function<void(const QJsonObject&)> done, std::function<void(int)> onError = {})
    {
        // A newer inspect() or a picked local folder invalidates this round-trip: a late reply
        // must not overwrite the source the dialog shows now.
        const int generation = m_inspectGeneration;
        QNetworkRequest request(QUrl(QStringLiteral("https://api.github.com/repos/") + m_repo + suffix));
        request.setAttribute(QNetworkRequest::RedirectPolicyAttribute, QNetworkRequest::SameOriginRedirectPolicy);
        request.setRawHeader("Accept", "application/vnd.github+json");
        request.setRawHeader("User-Agent", "XSEmuLauncher");
        request.setTransferTimeout(15000);
        QNetworkReply* reply = m_network->get(request);
        auto bytes = std::make_shared<QByteArray>();
        const auto receive = [bytes, reply] {
            if (bytes->size() <= kGithubResponseLimit)
                bytes->append(reply->read(kGithubResponseLimit + 1 - bytes->size()));
            if (bytes->size() > kGithubResponseLimit && reply->isRunning())
                reply->abort();
        };
        connect(reply, &QNetworkReply::readyRead, this, receive);
        connect(reply, &QNetworkReply::finished, this, [this, reply, bytes, generation, done = std::move(done), receive, onError = std::move(onError)] {
            receive();
            reply->deleteLater();
            if (generation != m_inspectGeneration)
                return;
            if (reply->error() != QNetworkReply::NoError || bytes->size() > kGithubResponseLimit) {
                const int code = reply->attribute(QNetworkRequest::HttpStatusCodeAttribute).toInt();
                if (onError) {
                    onError(code);
                    return;
                }
                failed(code == 404 ? QStringLiteral("GitHub couldn’t find a public repository at this URL.")
                                   : QStringLiteral("Couldn’t inspect the repository on GitHub. Check your connection or try again later."));
                return;
            }
            const QJsonObject value = QJsonDocument::fromJson(*bytes).object();
            if (value.isEmpty())
                failed(QStringLiteral("GitHub didn’t return a source record we can use."));
            else
                done(value);
        });
    }

    void inspect()
    {
        // A local folder takes the local path: no GitHub round-trip.
        if (!CustomRunner::localDir(m_url->text()).isEmpty()) {
            inspectLocal();
            return;
        }
        m_repo = CustomRunner::githubRepo(m_url->text()).toLower();
        if (m_repo.isEmpty()) {
            failed(QStringLiteral("Use a repository URL such as https://github.com/owner/repository."));
            return;
        }
        ++m_inspectGeneration; // a newer check invalidates the pending ones
        m_url->setReadOnly(true);
        m_action->setEnabled(false);
        m_status->setText(QStringLiteral("Checking the default branch on GitHub…"));
        request(QStringLiteral("/commits/HEAD"), [this](const QJsonObject& value) {
            QJsonObject source{{QStringLiteral("commit"), value.value(QStringLiteral("sha"))},
                               {QStringLiteral("tree"), value.value(QStringLiteral("commit")).toObject().value(QStringLiteral("tree")).toObject().value(QStringLiteral("sha"))},
                               {QStringLiteral("needsTables"), false}};
            const auto pin = CustomRunner::victory(m_repo, source);
            if (!pin) {
                failed(QStringLiteral("GitHub didn’t return a commit and tree we can pin."));
                return;
            }
            request(QStringLiteral("/git/trees/%1?recursive=1").arg(pin->tree), [this, source, pin = *pin](const QJsonObject& tree) mutable {
                bool needsTables = false;
                if (tree.value(QStringLiteral("sha")).toString() != pin.tree || !CustomRunner::matchesVictory(tree, &needsTables)) {
                    failed(QStringLiteral("This commit doesn’t match the supported community-runtime workspace. It needs a Cargo lockfile and the runtime's app and format crates."));
                    return;
                }
                source.insert(QStringLiteral("needsTables"), needsTables);
                // what this fork's own CLI can do decides whether it can pre-cache, and with which
                // command: read it at the pinned commit rather than guessing from the layout.
                const auto ready = [this, pin](QJsonObject pinned) {
                    m_source = pinned;
                    m_localDir = {};
                    m_url->setReadOnly(false);
                    m_action->setText(QStringLiteral("Build and install"));
                    m_action->setEnabled(pin.isPinned());
                    m_status->setText(QStringLiteral("Community-runtime layout found at commit %1.\n\n%2").arg(
                        pin.commit, pin.isPinned()
                            ? QStringLiteral("Build and install compiles victory.exe on this PC. The project and its dependencies can run code during the build. Continue only if you trust this source. The executable won’t launch automatically.")
                            : QStringLiteral("Building this runner requires 64-bit Windows.")));
                };
                request(QStringLiteral("/contents/apps/victory/src/main.rs?ref=%1").arg(pin.commit),
                        [ready, source](const QJsonObject& file) {
                            QJsonObject pinned = source;
                            const QByteArray mainRs =
                                QByteArray::fromBase64(file.value(QStringLiteral("content")).toString().toUtf8());
                            const QString contract = CustomRunner::precacheContract(mainRs);
                            if (!contract.isEmpty())
                                pinned.insert(QStringLiteral("precache"), contract);
                            pinned.insert(QStringLiteral("play"), CustomRunner::launchCommand(mainRs) == QLatin1String("play"));
                            ready(pinned);
                        },
                        [this, ready, source](int code) {
                            // no such file: the fork has no CLI to read, so no pre-cache. Any other
                            // failure is transient (offline, rate limit) and must not be frozen into
                            // the saved runner, which would drop its pre-cache for good.
                            if (code == 404)
                                ready(source);
                            else
                                failed(QStringLiteral("Couldn’t read this fork’s command line from GitHub. Check your connection, or try again when GitHub’s rate limit resets."));
                        });
            });
        });
    }

    void inspectLocal()
    {
        ++m_inspectGeneration; // a picked folder wins over any pending GitHub check
        const QString dir = CustomRunner::localDir(m_url->text());
        if (dir.isEmpty()) {
            failed(QStringLiteral("Use a repository URL such as https://github.com/owner/repository, or pick a folder with the community runtime's Rust workspace layout."));
            return;
        }
        bool needsTables = false;
        if (!CustomRunner::matchesVictoryLocal(dir, &needsTables)) {
            failed(QStringLiteral("This folder doesn’t match the supported community-runtime workspace. It needs a Cargo lockfile and the runtime's app and format crates."));
            return;
        }
        QFile mainRs(QDir(dir).filePath(QStringLiteral("apps/victory/src/main.rs")));
        if (!mainRs.open(QIODevice::ReadOnly)) {
            failed(QStringLiteral("Couldn’t read apps/victory/src/main.rs in this folder."));
            return;
        }
        const QByteArray source = mainRs.readAll();
        QJsonObject pinned{{QStringLiteral("needsTables"), needsTables},
                           {QStringLiteral("play"), CustomRunner::launchCommand(source) == QLatin1String("play")}};
        const QString contract = CustomRunner::precacheContract(source);
        if (!contract.isEmpty())
            pinned.insert(QStringLiteral("precache"), contract);
        m_localDir = dir;
        m_localName = QDir(dir).dirName();
        m_repo = {};
        m_source = pinned;
        m_desc->setText(CustomRunner::defaultLocalSummary());
        m_descLabel->show();
        m_desc->show();
        m_url->setReadOnly(false);
        m_action->setText(QStringLiteral("Build and install"));
        m_action->setEnabled(true);
        m_status->setText(QStringLiteral("Community-runtime layout found in %1.\n\nBuild and install compiles victory.exe on this PC. The project and its dependencies can run code during the build. Continue only if you trust this source. The executable won’t launch automatically.").arg(QDir::toNativeSeparators(dir)));
    }

    Services& m_services;
    QNetworkAccessManager* m_network;
    QLineEdit* m_url;
    Label* m_descLabel;
    QLineEdit* m_desc;
    Label* m_status;
    Button* m_action;
    // Every inspect() round-trip and every picked folder bumps this; a reply from an
    // earlier generation is ignored so it cannot overwrite the newer source.
    int m_inspectGeneration = 0;
    QString m_repo;
    QString m_localDir;
    QString m_localName;
    QJsonObject m_source;
};

}

void openCustomRunnerDialog(QWidget* window, Services& services)
{
    (new CustomRunnerDialog(window, services))->open();
}
