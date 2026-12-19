import 'dart:async';
import 'dart:ui';

import 'package:dsh_client/dsh_client.dart' show AgentQuestionRequest;
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';

import 'app.dart';
import 'desktop/local_computer.dart' show LocalComputerController, localHostProvider, thisComputerOverrides;
import 'desktop/platform.dart';
import 'desktop/this_computer.dart' show thisComputerProvider, ThisComputerPhase;
import 'desktop/ui/window_controls.dart' show windowControlsProvider;
import 'desktop/window.dart';
import 'dev/frame_probe.dart';
import 'diagnostics/app_error_log.dart';
import 'feel/feel.dart';
import 'launch/launch_state.dart';
import 'links/page_links.dart' show registerPageLink, tavernPageLink;
import 'runtime/local_paths.dart';
import 'state/account_state.dart' show accountProvider;
import 'state/agent_backend_state.dart' show AgentBackendChoiceController, agentChatProvider, agentDraftProvider;
import 'state/composer_quote.dart' show composerQuoteProvider;
import 'state/draft_store.dart';
import 'state/hosts_state.dart' show HostRef, relayAccountProvider;
import 'state/locale_state.dart';
import 'state/notify_state.dart' show callChatProvider;
import 'state/plugins_state.dart' show pluginInstallsProvider;
import 'state/streaming_asr_model_state.dart' show streamingAsrModelProvider;
import 'state/update_state.dart' show appUpdateProvider;
import 'state/voice_model_state.dart' show voiceModelProvider;
import 'state/voice_state.dart' show voiceInputActiveProvider;
import 'state/workshop_install_state.dart' show workshopInstallProvider;
import 'ui/common/third_party_licenses.dart';
import 'ui/fx/metal/metal_shader.dart';
import 'ui/fx/waves/distortion_wave.dart';
import 'ui/settings/font_licenses.dart';
import 'ui/tavern/tavern_home_page.dart';
import 'ui/theme/theme.dart';

Future<void> main([List<String> args = const []]) => runWithFrameProbe(() => _startApp(args));

Future<void> _startApp([List<String> args = const []]) async {
  if (!frameProbeEnabled) SteadyFrameBinding();
  WidgetsFlutterBinding.ensureInitialized();
  appErrorCapture.install();
  // The first frame is already in the chosen language (设置 → 语言), and is the launch
  // window's own picture (启动画面, lib/launch/launch_state.dart).
  // Preload language, launch frame, local paths, and startup agent so frame 1
  // enters the configured engine directly without flashing DSH.
  await Future.wait([
    AppLanguageController.load(),
    LaunchController.begin(),
    LocalPaths.load(),
    AgentBackendChoiceController.preload(defaultHost: isDesktop ? HostRef.thisComputer : HostRef.local),
  ]);
  // MIT / OFL notices must ship with the APK, not just the sources.
  // 声音与触感: the stored choices and the launch sound first; the remaining 16 WAVs
  // and shader warmups defer until after the first frame / launch settles.
  unawaited(Feel.load(deferRest: true));
  registerThirdPartyLicenses();
  registerFontLicenses();
  // dshgo://open/tavern: the page lives in ui/, which links/ does not import.
  registerPageLink(tavernPageLink, () => const TavernHomePage());
  // Edge-to-edge with transparent system bars; pages refine the icon brightness
  // through AnnotatedRegion(dshSystemOverlay(...)).
  if (isDesktop) {
    // No system bars to colour; the window is set up (frameless, remembered place, tray) first.
    final container = ProviderContainer(
      overrides: [...thisComputerOverrides(), windowControlsProvider.overrideWithValue(DesktopWindow.instance)],
    );
    DesktopWindow.instance.onBeforeQuit = () => container.exists(thisComputerProvider)
        ? (container.read(thisComputerProvider.notifier) as LocalComputerController).stopForQuit()
        : container.read(localHostProvider).stopForQuit();
    DesktopWindow.instance.onQuitCancelled = () {
      if (container.exists(thisComputerProvider)) {
        (container.read(thisComputerProvider.notifier) as LocalComputerController).resumeAfterCancelledQuit();
      } else {
        container.read(localHostProvider).resumeAfterCancelledQuit();
      }
    };
    DesktopWindow.instance.canReleaseUi = () => canReleaseDesktopUi(container);
    DesktopWindow.instance.draftRevision = () =>
        container.exists(draftStoreProvider) ? container.read(draftStoreProvider.notifier).revision : 0;
    DesktopWindow.instance.saveBeforeRelease = () async =>
        !container.exists(draftStoreProvider) || await container.read(draftStoreProvider.notifier).flushForRelease();
    await DesktopWindow.instance.init(startMinimized: args.contains('--minimized'));
    if (args.contains('--minimized')) container.read(thisComputerProvider);
    runApp(UncontrolledProviderScope(container: container, child: const DshApp()));
  } else {
    SystemChrome.setEnabledSystemUIMode(SystemUiMode.edgeToEdge);
    SystemChrome.setSystemUIOverlayStyle(dshSystemOverlay(PlatformDispatcher.instance.platformBrightness));
    runApp(const ProviderScope(child: DshApp()));
  }
  _scheduleDeferredWarmup();
}

// Reading an unmounted provider can itself start a login, connection or Host.
bool canReleaseDesktopUi(ProviderContainer container) {
  if (container.exists(thisComputerProvider) &&
      container.read(thisComputerProvider).phase == ThisComputerPhase.starting) {
    return false;
  }
  if (container.exists(accountProvider) && container.read(accountProvider).signingIn) return false;
  if (container.exists(relayAccountProvider) && container.read(relayAccountProvider).value?.loggingIn == true) {
    return false;
  }
  if (container.exists(appUpdateProvider) && container.read(appUpdateProvider).busy) return false;
  if (container.exists(workshopInstallProvider) && container.read(workshopInstallProvider).busy) return false;
  if (container.exists(pluginInstallsProvider) &&
      container.read(pluginInstallsProvider).values.any((job) => job.isActive)) {
    return false;
  }
  if (container.exists(voiceModelProvider) && container.read(voiceModelProvider).busy) return false;
  if (container.exists(streamingAsrModelProvider) && container.read(streamingAsrModelProvider).busy) return false;
  if (container.exists(composerQuoteProvider) && container.read(composerQuoteProvider).isNotEmpty) return false;
  if (container.exists(voiceInputActiveProvider) && container.read(voiceInputActiveProvider)) return false;
  if (container.exists(callChatProvider) && container.read(callChatProvider) != null) return false;
  if (container.exists(agentDraftProvider) && container.read(agentDraftProvider) != null) return false;
  if (container.exists(agentChatProvider)) {
    final chat = container.read(agentChatProvider);
    if (chat.pending != null || chat.questions.any((q) => q.isSignIn)) return false;
  }
  return !container.exists(draftStoreProvider) || container.read(draftStoreProvider.notifier).canReleaseUi;
}

void _scheduleDeferredWarmup() {
  void runWarmup() {
    unawaited(Feel.loadRestSounds());
    // The effects' shaders load off the launch path so the first wave or metal
    // word is ready without contending with cold start or the whale motion.
    unawaited(DistortionWave.precache());
    unawaited(MetalShader.load());
  }

  WidgetsBinding.instance.addPostFrameCallback((_) {
    final launch = LaunchController.active.value;
    if (launch == null || launch.phase == LaunchPhase.leaving || launch.phase == LaunchPhase.gone) {
      runWarmup();
      return;
    }
    void onLaunch() {
      if (launch.phase == LaunchPhase.leaving || launch.phase == LaunchPhase.gone) {
        launch.removeListener(onLaunch);
        runWarmup();
      }
    }

    launch.addListener(onLaunch);
  });
}
