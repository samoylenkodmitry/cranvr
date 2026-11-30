// A small OpenVR game for cranvr's tests. It does what an OpenVR game does at the start and in each
// frame, through OpenComposite and the OpenXR runtime that cranvr-host serves:
//
//   - It finds the OpenVR runtime as Valve's openvr_api.dll does, through
//     %LOCALAPPDATA%\openvr\openvrpaths.vrpath, loads bin\vrclient_x64.dll from there and starts it as
//     VRApplication_Scene. Without that file it fails, so the test fails when cranvr's choice of
//     OpenComposite does not reach the prefix.
//   - It makes a Direct3D 11 device, a render target for each eye at the recommended size, and runs
//     WaitGetPoses, Submit and PostPresentHandoff for the time that --seconds says.
//   - It reads the head pose and, with --expect-input, the legacy controller state, which the
//     scripted controllers of cranvr-probe move (a pull of the left grip, the right trigger at 0.75,
//     the A button), the button events of the left grip and of A (VREvent_ButtonPress and
//     VREvent_ButtonUnpress), and the controllers' poses in the array that WaitGetPoses fills, as a game with no
//     action manifest reads them (valid in 90 percent of the frames before the last 8 seconds, the left
//     one where the probe holds it, the right one swinging). The probe's head must stand still for
//     this (cranvr-probe --still-head): the game's room is then the probe's room.
//
// The last line is "openvr_smoke: PASS" or "openvr_smoke: FAIL ...". The program takes no part of
// Valve's code except the headers of OpenComposite's OpenVRHeaders (BSD 3-Clause).
//
// With --load-only --runtime DIR it only loads DIR\bin\vrclient_x64.dll and asks it for its core, as
// scripts/setup-wine.sh does to check an install. The runtime is then not found by the path file.
//
// --app-type watchdog|background|utility|overlay|other starts the runtime as that application type, not as a scene,
// and passes when VR_Init returns an init error within 10 seconds. Steam starts OpenVR as its watchdog when SteamVR is
// installed. OpenComposite runs scenes only, and its message box for another type stopped Steam's main loop until
// Steam ended itself (cranvr's OpenComposite patch 0011). A message box keeps VR_Init from returning, so the program
// fails after 10 seconds and ends itself. scripts/setup-wine.sh runs it with --runtime after each install.
//
// --format rgba|bgra|bgra-typeless picks the format of the eye textures: R8G8B8A8_UNORM (the default; the runtime
// of cranvr offers B8G8R8A8 only, so OpenComposite converts it with a draw), B8G8R8A8_UNORM (copied as it is) and
// B8G8R8A8_TYPELESS with a UNORM view, which is the texture that a game such as Serious Sam VR submits.
//
// --actions touch|vive|both tests IVRInput, the way a game that ships an action manifest uses it. The program
// writes a manifest and the default bindings that such a game ships (for Touch controllers, for the Vive wand or
// for both) to a folder in %TEMP%, sets the manifest, and in each frame it updates the action set and reads the
// actions that the probe's scripted controllers drive (the left grip, the right trigger, A, the right stick) and
// both hands' poses. It also pulses the left hand's haptic output while the grip is down. With --expect-input the
// run fails when an action does not fire.
//
// --expect-hz N fails the run when the display frequency that the runtime reports to a game differs from N.
//
// The frame loop reports where the time goes and how long each frame lasted (the intervals between the
// returns of WaitGetPoses, as a histogram in periods of the display's refresh). --no-input leaves the
// controller reads out to show what they cost.
//
// --trace-poses prints the legacy pose of each controller (the poses that WaitGetPoses fills) every half second.
//
// --overlay keeps an overlay (IVROverlay) with a texture up for the whole run and sets its texture in each frame, as a
// loading screen does. The runtime of cranvr takes no quad layer: the frames of the program must reach the host all
// the same (scripts/e2e.sh --openvr-overlay checks the host's count of game frames).
//
// --gl draws with OpenGL instead of Direct3D 11, as Google Earth VR does: it asks for a context of OpenGL 3.2 with the
// compatibility profile, draws the changing rows with a shader of GLSL 1.10 (attribute, varying, gl_FragColor) and
// submits one texture that holds both eyes side by side, each eye with its half in the bounds. OpenComposite copies
// OpenGL textures into the runtime's Direct3D 11 images. scripts/e2e.sh --openvr-gl runs it.
//
// --vulkan draws with Vulkan, as a Vulkan game does: the instance and device extensions that the runtime asks for, the
// physical device of GetOutputDevice, an image per eye (R8G8B8A8_UNORM, or B8G8R8A8_UNORM with --format bgra) with
// --samples N samples, and a render pass that clears it. Each eye is exact black with a dim gray band down its left
// edge and a block of the eye's color in its upper half; the block's green changes in each frame. OpenComposite copies
// each image into the runtime's images on the GPU: a resolve for samples, a blit for a format that the runtime does
// not offer. scripts/e2e.sh --openvr-vulkan runs it.
//
// --threads calls OpenVR from a second thread for the whole run, as Source 2 games do: the poses of every device, the
// projection of an eye and the controllers' state (with --actions the actions' data). The first submit of the frame loop
// makes OpenComposite restart its session on the game's device. The second thread's calls must neither crash nor see the
// session that the restart destroys (cranvr issue #216).
//
// --mailbox sends a loading screen through OpenVR's mailbox (IVRMailbox_001), as Half-Life: Alyx does: the message
// "begin_loading" of the game's first level before the first submit, "show_message" with "Press Trigger To Start" after
// 30 frames, which come after OpenComposite's restart of its session, and "end_loading" after 90 frames, while the
// probe still streams. The messages go to the address "smoke/interstitials": the host knows them by their type, not by
// the game's address.
// scripts/e2e.sh --openvr-mailbox checks that the probe gets the screens in this order.
//
// --skybox calls SetSkyboxOverride with six colored mipmapped cube faces (Front green, Back red, Left cyan, Right
// magenta, Top blue, Bottom yellow) after 60 frames, stops submitting frames for 2 s while the host draws the skybox
// around the head, then calls ClearSkyboxOverride and resumes submitting. scripts/e2e.sh --openvr-skybox checks the
// host's rendered skybox eye pictures for the expected face colors.
//
// Usage: openvr_smoke.exe [--seconds N] [--expect-input] [--no-input] [--trace-poses] [--actions MODE] [--expect-hz N] [--overlay] [--format F]
//                         [--threads] [--mailbox] [--skybox] [--gl | --vulkan [--samples N]] [--load-only --runtime DIR] [--app-type TYPE [--runtime DIR]]

#ifndef NOMINMAX
#define NOMINMAX
#endif
#define WIN32_LEAN_AND_MEAN
#include <windows.h>

#include <d3d11.h>
#include <dxgi.h>
#include <GL/gl.h>
#include <vulkan/vulkan.h>

#include <algorithm>
#include <atomic>
#include <chrono>
#include <cstdarg>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <direct.h>
#include <fstream>
#include <sstream>
#include <string>
#include <thread>
#include <utility>
#include <vector>

// The header declares the API as plain functions when it is built static: this program defines them
#define OPENVR_BUILD_STATIC
#include "openvr-2.5.1.h"
#include "custom_interfaces/IVRClientCore_003.h"

// The mailbox of OpenVR that Half-Life: Alyx uses (IVRMailbox_001). No SDK holds it. The order of the methods is the
// one that OpenComposite answers (its custom_interfaces/IVRMailbox_001.h). The third method is SendMessage there, a
// name that windows.h takes for a macro. The class stands outside the anonymous namespace: GCC knows every class
// that derives from a class of internal linkage, finds none here and takes a call of its methods for one that never
// runs.
class Mailbox {
public:
	virtual uint32_t RegisterMailbox(const char* name, uint64_t* handle) = 0;
	virtual uint32_t UnregisterMailbox(uint64_t handle) = 0;
	virtual uint32_t Send(uint64_t handle, const char* address, const char* message) = 0;
	virtual uint32_t ReadMessage(uint64_t handle, char* buffer, uint32_t length, uint32_t* written) = 0;
};

namespace {

// The messages of Half-Life: Alyx at the start of its first level, in the form that OpenComposite logged, with lines of
// this program in place of the game's tip and description
const char* const kBeginLoading = "{\n\t\"type\": \"begin_loading\",\n\t\"mapName\": \"a1_intro_world\",\n\t\"chapter\": \"\",\n"
                                  "\t\"tipText\": \"TIP: This line stands for a game's tip. It is long enough to wrap on the panel in the headset.\",\n"
                                  "\t\"description\": \"This line stands for the description of the level. A game sends a few sentences here while it loads, so the panel shows three or four lines of it.\",\n"
                                  "\t\"loadingText\": \"LOADING\",\n\t\"facingAngle\": 0.000000\n}";
const char* const kShowMessage = "{\n\t\"type\": \"show_message\",\n\t\"text\": \"Press Trigger To Start\"\n}";
const char* const kEndLoading = "{\n\t\"type\": \"end_loading\"\n}";
const char* const kMailboxAddress = "smoke/interstitials";

void say(const char* format, ...) __attribute__((format(printf, 1, 2)));
void say(const char* format, ...)
{
	va_list args;
	va_start(args, format);
	std::printf("openvr_smoke: ");
	std::vprintf(format, args);
	std::printf("\n");
	std::fflush(stdout);
	va_end(args);
}

int fail(const char* what)
{
	say("FAIL %s", what);
	return 1;
}

// === The part of openvr_api.dll that loads the runtime ===
//
// Valve's loader reads openvrpaths.vrpath, a JSON file with the runtime's folder, and loads
// <runtime>\bin\vrclient_x64.dll. It asks that DLL for the IVRClientCore and starts it.

HMODULE g_client_dll = nullptr;
vr::IVRClientCore_003::IVRClientCore* g_core = nullptr;
uint32_t g_token = 0;
std::string g_runtime_path;
bool g_runtime_given = false; // --runtime: no path file

std::string vrpath_file()
{
	const char* local = std::getenv("LOCALAPPDATA");
	return std::string(local ? local : "") + "\\openvr\\openvrpaths.vrpath";
}

// The first string of the "runtime" array, with the JSON escapes of a path undone
bool read_runtime_path(const std::string& file, std::string& path)
{
	std::ifstream in(file, std::ios::binary);
	if (!in) {
		return false;
	}
	std::stringstream text;
	text << in.rdbuf();
	const std::string json = text.str();
	size_t at = json.find("\"runtime\"");
	if (at == std::string::npos || (at = json.find('[', at)) == std::string::npos || (at = json.find('"', at)) == std::string::npos) {
		return false;
	}
	path.clear();
	for (size_t i = at + 1; i < json.size() && json[i] != '"'; i++) {
		if (json[i] == '\\' && i + 1 < json.size()) {
			i++;
		}
		path += json[i];
	}
	return !path.empty();
}

vr::EVRInitError load_runtime()
{
	if (g_core) {
		return vr::VRInitError_None;
	}
	const std::string file = vrpath_file();
	if (!g_runtime_given && !read_runtime_path(file, g_runtime_path)) {
		say("no runtime in %s", file.c_str());
		return vr::VRInitError_Init_PathRegistryNotFound;
	}
	say("runtime path %s (%s)", g_runtime_path.c_str(), g_runtime_given ? "given" : file.c_str());
	const std::string dll = g_runtime_path + "\\bin\\vrclient_x64.dll";
	g_client_dll = LoadLibraryExA(dll.c_str(), nullptr, LOAD_WITH_ALTERED_SEARCH_PATH);
	if (!g_client_dll) {
		say("cannot load %s (error %lu)", dll.c_str(), GetLastError());
		return vr::VRInitError_Init_VRClientDLLNotFound;
	}
	using Factory = void* (*)(const char*, int*);
	const auto factory = reinterpret_cast<Factory>(reinterpret_cast<void*>(GetProcAddress(g_client_dll, "VRClientCoreFactory")));
	if (!factory) {
		return vr::VRInitError_Init_FactoryNotFound;
	}
	int code = 0;
	g_core = static_cast<vr::IVRClientCore_003::IVRClientCore*>(factory(vr::IVRClientCore_003::IVRClientCore_Version, &code));
	return g_core ? vr::VRInitError_None : vr::VRInitError_Init_InterfaceNotFound;
}

} // namespace

VR_INTERFACE uint32_t VR_CALLTYPE VR_InitInternal2(vr::EVRInitError* error, vr::EVRApplicationType type, const char* startup)
{
	vr::EVRInitError result = load_runtime();
	if (result == vr::VRInitError_None) {
		result = g_core->Init(type, startup);
		if (result == vr::VRInitError_None) {
			g_token++;
		}
	}
	if (error) {
		*error = result;
	}
	return result == vr::VRInitError_None ? g_token : 0;
}

VR_INTERFACE uint32_t VR_CALLTYPE VR_InitInternal(vr::EVRInitError* error, vr::EVRApplicationType type)
{
	return VR_InitInternal2(error, type, nullptr);
}

VR_INTERFACE void VR_CALLTYPE VR_ShutdownInternal()
{
	if (g_core) {
		g_core->Cleanup();
		g_core = nullptr;
	}
}

VR_INTERFACE void* VR_CALLTYPE VR_GetGenericInterface(const char* version, vr::EVRInitError* error)
{
	if (!g_core) {
		if (error) {
			*error = vr::VRInitError_Init_NotInitialized;
		}
		return nullptr;
	}
	return g_core->GetGenericInterface(version, error);
}

VR_INTERFACE bool VR_CALLTYPE VR_IsInterfaceVersionValid(const char* version)
{
	return g_core && g_core->IsInterfaceVersionValid(version) == vr::VRInitError_None;
}

VR_INTERFACE uint32_t VR_CALLTYPE VR_GetInitToken()
{
	return g_token;
}

VR_INTERFACE bool VR_CALLTYPE VR_IsHmdPresent()
{
	return load_runtime() == vr::VRInitError_None && g_core->BIsHmdPresent();
}

VR_INTERFACE bool VR_CALLTYPE VR_IsRuntimeInstalled()
{
	std::string path;
	return read_runtime_path(vrpath_file(), path);
}

VR_INTERFACE bool VR_GetRuntimePath(char* buffer, uint32_t size, uint32_t* required)
{
	std::string path;
	if (!read_runtime_path(vrpath_file(), path)) {
		return false;
	}
	if (required) {
		*required = static_cast<uint32_t>(path.size() + 1);
	}
	if (size <= path.size()) {
		return false;
	}
	std::memcpy(buffer, path.c_str(), path.size() + 1);
	return true;
}

VR_INTERFACE const char* VR_CALLTYPE VR_GetVRInitErrorAsSymbol(vr::EVRInitError error)
{
	return g_core ? g_core->GetIDForVRInitError(error) : "VRInitError";
}

VR_INTERFACE const char* VR_CALLTYPE VR_GetVRInitErrorAsEnglishDescription(vr::EVRInitError error)
{
	return g_core ? g_core->GetEnglishStringForHmdError(error) : "VR runtime is not loaded";
}

namespace {

// A game that MSVC built calls a virtual method that returns a struct as (this, the address of the
// result, the arguments): the first argument after `this` is where the result goes. GCC passes the two
// the other way round, so calling the interface class from this program (built by GCC) would hide a
// mismatch in OpenComposite's vtable. This calls the way a game does, through the vtable slot.
template <class Result, class... Args>
Result* msvc_call(void* object, int slot, Result* out, Args... args)
{
	using Method = Result* (*)(void*, Result*, Args...);
	void** vtable = *reinterpret_cast<void***>(object);
	return reinterpret_cast<Method>(vtable[slot])(object, out, args...);
}

template <class T>
void release(T*& object)
{
	if (object) {
		object->Release();
		object = nullptr;
	}
}

bool finite_pose(const vr::HmdMatrix34_t& m)
{
	for (const auto& row : m.m) {
		for (const float v : row) {
			if (!std::isfinite(v)) {
				return false;
			}
		}
	}
	return true;
}


// === IVRInput: a manifest with default bindings, as a game ships it ===

const char* kActionManifest = R"JSON({
  "version": 1,
  "minimum_runtime_version": 1,
  "default_bindings": [
%BINDINGS%
  ],
  "actions": [
    { "name": "/actions/default/in/Grab", "type": "boolean", "requirement": "suggested" },
    { "name": "/actions/default/in/TriggerPull", "type": "vector1", "requirement": "suggested" },
    { "name": "/actions/default/in/TriggerClick", "type": "boolean", "requirement": "optional" },
    { "name": "/actions/default/in/Stick", "type": "vector2", "requirement": "optional" },
    { "name": "/actions/default/in/ButtonA", "type": "boolean", "requirement": "optional" },
    { "name": "/actions/default/in/Hand", "type": "pose", "requirement": "mandatory" },
    { "name": "/actions/default/out/Haptic", "type": "vibration", "requirement": "suggested" }
  ],
  "action_sets": [ { "name": "/actions/default", "usage": "leftright" } ],
  "localization": [ { "language_tag": "en_US", "/actions/default": "Default", "/actions/default/in/Grab": "Grab" } ]
})JSON";

// The sources of a binding file. Touch controllers name the A button and the thumbstick, the Vive wand a
// button on its trackpad ("click") and the trackpad.
std::string binding_file(const char* controller_type, bool touch)
{
	std::string text = std::string("{\n  \"controller_type\": \"") + controller_type + "\",\n  \"name\": \"cranvr smoke\",\n  \"description\": \"\",\n";
	text += "  \"bindings\": {\n    \"/actions/default\": {\n      \"sources\": [\n";
	text += R"JSON(        { "path": "/user/hand/left/input/grip", "mode": "button", "parameters": { "click_activate_threshold": "0.8", "click_deactivate_threshold": "0.7" },
          "inputs": { "click": { "output": "/actions/default/in/Grab" } } },
        { "path": "/user/hand/right/input/trigger", "mode": "trigger",
          "inputs": { "pull": { "output": "/actions/default/in/TriggerPull" }, "click": { "output": "/actions/default/in/TriggerClick" } } },
)JSON";
	if (touch) {
		text += R"JSON(        { "path": "/user/hand/right/input/thumbstick", "mode": "joystick", "inputs": { "position": { "output": "/actions/default/in/Stick" } } },
        { "path": "/user/hand/right/input/a", "mode": "button", "inputs": { "click": { "output": "/actions/default/in/ButtonA" } } }
)JSON";
	} else {
		text += R"JSON(        { "path": "/user/hand/right/input/trackpad", "mode": "trackpad", "inputs": { "position": { "output": "/actions/default/in/Stick" } } },
        { "path": "/user/hand/right/input/application_menu", "mode": "button", "inputs": { "click": { "output": "/actions/default/in/ButtonA" } } }
)JSON";
	}
	text += R"JSON(      ],
      "poses": [
        { "output": "/actions/default/in/Hand", "path": "/user/hand/left/pose/raw" },
        { "output": "/actions/default/in/Hand", "path": "/user/hand/right/pose/raw" }
      ],
      "haptics": [
        { "output": "/actions/default/out/Haptic", "path": "/user/hand/left/output/haptic" },
        { "output": "/actions/default/out/Haptic", "path": "/user/hand/right/output/haptic" }
      ]
    }
  }
}
)JSON";
	return text;
}

bool write_file(const std::string& path, const std::string& text)
{
	std::ofstream out(path, std::ios::binary);
	out << text;
	return static_cast<bool>(out);
}

// What the actions did over the run
struct ActionTest {
	vr::IVRInput* input = nullptr;
	vr::VRActionSetHandle_t set = 0;
	vr::VRActionHandle_t grab = 0, pull = 0, click = 0, stick = 0, button_a = 0, hand = 0, haptic = 0;
	vr::VRInputValueHandle_t left = 0, right = 0;
	bool touch = true;

	bool grab_seen = false, click_seen = false, a_seen = false, stick_seen = false;
	bool grab_active = false, pull_active = false, pose_active[2] = {};
	float pull_max = 0.0f, stick_max = 0.0f;
	uint64_t errors = 0, haptic_pulses = 0;
	vr::EVRInputError first_error = vr::VRInputError_None;
	float pose_x_min[2] = { 1e9f, 1e9f }, pose_x_max[2] = { -1e9f, -1e9f }, pose_y[2] = {}, pose_z[2] = {};
	uint64_t pose_valid[2] = {}, frames = 0;
	// The first frame with a valid pose, and how often the pose went from valid to not valid
	uint64_t pose_first[2] = { 0, 0 }, pose_flips[2] = {};
	bool pose_was_valid[2] = {};
	bool haptic_was_down = false;

	void note(vr::EVRInputError error)
	{
		if (error != vr::VRInputError_None) {
			errors++;
			if (first_error == vr::VRInputError_None) {
				first_error = error;
			}
		}
	}

	bool setup(const std::string& mode)
	{
		const bool with_touch = mode == "touch" || mode == "both";
		const bool with_vive = mode == "vive" || mode == "both";
		touch = with_touch;
		char temp[MAX_PATH] = {};
		GetTempPathA(sizeof(temp), temp);
		const std::string dir = std::string(temp) + "cranvr-openvr-actions";
		_mkdir(dir.c_str());
		std::string bindings;
		if (with_touch) {
			bindings += "    { \"controller_type\": \"oculus_touch\", \"binding_url\": \"bindings_oculus_touch.json\" }";
			write_file(dir + "\\bindings_oculus_touch.json", binding_file("oculus_touch", true));
		}
		if (with_vive) {
			bindings += std::string(bindings.empty() ? "" : ",\n") + "    { \"controller_type\": \"vive_controller\", \"binding_url\": \"bindings_vive_controller.json\" }";
			write_file(dir + "\\bindings_vive_controller.json", binding_file("vive_controller", false));
		}
		std::string manifest = kActionManifest;
		manifest.replace(manifest.find("%BINDINGS%"), 10, bindings);
		const std::string manifest_path = dir + "\\actions.json";
		if (!write_file(manifest_path, manifest)) {
			say("cannot write %s", manifest_path.c_str());
			return false;
		}
		input = vr::VRInput();
		if (!input) {
			say("no IVRInput");
			return false;
		}
		vr::EVRInputError error = input->SetActionManifestPath(manifest_path.c_str());
		say("SetActionManifestPath(%s): error %d", manifest_path.c_str(), static_cast<int>(error));
		if (error != vr::VRInputError_None) {
			return false;
		}
		const struct { const char* name; vr::VRActionHandle_t* handle; } actions[] = {
			{ "/actions/default/in/Grab", &grab }, { "/actions/default/in/TriggerPull", &pull }, { "/actions/default/in/TriggerClick", &click },
			{ "/actions/default/in/Stick", &stick }, { "/actions/default/in/ButtonA", &button_a }, { "/actions/default/in/Hand", &hand },
			{ "/actions/default/out/Haptic", &haptic },
		};
		for (const auto& action : actions) {
			error = input->GetActionHandle(action.name, action.handle);
			if (error != vr::VRInputError_None || *action.handle == vr::k_ulInvalidActionHandle) {
				say("GetActionHandle(%s): error %d", action.name, static_cast<int>(error));
				return false;
			}
		}
		if (input->GetActionSetHandle("/actions/default", &set) != vr::VRInputError_None || set == vr::k_ulInvalidActionSetHandle) {
			say("GetActionSetHandle failed");
			return false;
		}
		if (input->GetInputSourceHandle("/user/hand/left", &left) != vr::VRInputError_None || input->GetInputSourceHandle("/user/hand/right", &right) != vr::VRInputError_None) {
			say("GetInputSourceHandle failed");
			return false;
		}
		say("the manifest is loaded (%s bindings): 7 actions, 1 action set", mode.c_str());
		return true;
	}

	void frame(vr::TrackedDevicePose_t* poses)
	{
		(void)poses;
		frames++;
		vr::VRActiveActionSet_t active{};
		active.ulActionSet = set;
		note(input->UpdateActionState(&active, sizeof(active), 1));

		vr::InputDigitalActionData_t digital{};
		if (input->GetDigitalActionData(grab, &digital, sizeof(digital), vr::k_ulInvalidInputValueHandle) == vr::VRInputError_None) {
			grab_active |= digital.bActive;
			grab_seen |= digital.bActive && digital.bState;
			// The left grip drives a haptic pulse, as a game's "grab" feedback does
			if (digital.bActive && digital.bState && !haptic_was_down) {
				note(input->TriggerHapticVibrationAction(haptic, 0.0f, 0.1f, 160.0f, 0.8f, left));
				haptic_pulses++;
			}
			haptic_was_down = digital.bActive && digital.bState;
		} else {
			note(vr::VRInputError_InvalidHandle);
		}
		if (input->GetDigitalActionData(click, &digital, sizeof(digital), vr::k_ulInvalidInputValueHandle) == vr::VRInputError_None) {
			click_seen |= digital.bActive && digital.bState;
		}
		if (input->GetDigitalActionData(button_a, &digital, sizeof(digital), vr::k_ulInvalidInputValueHandle) == vr::VRInputError_None) {
			a_seen |= digital.bActive && digital.bState;
		}
		vr::InputAnalogActionData_t analog{};
		if (input->GetAnalogActionData(pull, &analog, sizeof(analog), vr::k_ulInvalidInputValueHandle) == vr::VRInputError_None) {
			pull_active |= analog.bActive;
			pull_max = std::max(pull_max, analog.x);
		}
		if (input->GetAnalogActionData(stick, &analog, sizeof(analog), vr::k_ulInvalidInputValueHandle) == vr::VRInputError_None) {
			stick_max = std::max(stick_max, analog.x);
			stick_seen |= analog.bActive && std::fabs(analog.x) > 0.3f;
		}
		const vr::VRInputValueHandle_t hands[2] = { left, right };
		for (int i = 0; i < 2; i++) {
			vr::InputPoseActionData_t pose{};
			if (input->GetPoseActionDataForNextFrame(hand, vr::TrackingUniverseStanding, &pose, sizeof(pose), hands[i]) == vr::VRInputError_None) {
				pose_active[i] |= pose.bActive;
				const bool valid_now = pose.bActive && pose.pose.bPoseIsValid;
				if (pose_was_valid[i] && !valid_now) {
					pose_flips[i]++;
				}
				pose_was_valid[i] = valid_now;
				if (pose.bActive && pose.pose.bPoseIsValid) {
					if (pose_valid[i] == 0) {
						pose_first[i] = frames;
					}
					pose_valid[i]++;
					const auto& m = pose.pose.mDeviceToAbsoluteTracking.m;
					pose_x_min[i] = std::min(pose_x_min[i], m[0][3]);
					pose_x_max[i] = std::max(pose_x_max[i], m[0][3]);
					pose_y[i] = m[1][3];
					pose_z[i] = m[2][3];
				}
			}
		}
	}

	// Returns the failure text, or nullptr
	const char* verdict(bool expect)
	{
		say("actions: %llu frames, %llu errors (first %d); grab (left grip) %s, trigger pull up to %.2f, trigger click %s, A %s, stick x up to %.2f%s; "
		    "haptic pulses sent %llu",
		    static_cast<unsigned long long>(frames), static_cast<unsigned long long>(errors), static_cast<int>(first_error), grab_seen ? "seen" : "never",
		    pull_max, click_seen ? "seen" : "never", a_seen ? "seen" : "never", stick_max, stick_seen ? "" : " (not seen)", static_cast<unsigned long long>(haptic_pulses));
		for (int i = 0; i < 2; i++) {
			say("pose of the %s hand: %s, %llu valid (first at frame %llu, %llu times lost), x from %.3f to %.3f, y %.3f, z %.3f", i == 0 ? "left" : "right",
			    pose_active[i] ? "active" : "inactive", static_cast<unsigned long long>(pose_valid[i]), static_cast<unsigned long long>(pose_first[i]),
			    static_cast<unsigned long long>(pose_flips[i]), pose_x_min[i], pose_x_max[i], pose_y[i], pose_z[i]);
		}
		if (errors) {
			return "an IVRInput call failed";
		}
		if (!expect) {
			return nullptr;
		}
		// The runtime drops a controller's pose for a frame when the headset's last sample is older than its freshness
		// limit, which a Mac under load does now and then (the profile stays). A run on a quiet Mac holds above 98 percent.
		if (!pose_active[0] || !pose_active[1] || pose_valid[0] < (frames - pose_first[0]) * 8 / 10 || pose_valid[1] < (frames - pose_first[1]) * 8 / 10) {
			return "a hand's pose action was not active and valid in 80 percent of the frames";
		}
		// The probe's left grip stays at x -0.2 (the pose of /pose/raw sits a few centimeters off the grip) and the
		// right one swings 10 cm to each side of 0.25
		if (std::fabs(pose_x_min[0] - -0.2f) > 0.1f || pose_x_max[0] - pose_x_min[0] > 0.02f) {
			return "the left hand's pose is not where the probe holds it";
		}
		if (pose_x_max[1] - pose_x_min[1] < 0.15f) {
			return "the right hand's pose does not swing as the probe's does";
		}
		// The probe's hands are 1.1 to 1.2 m above its floor, which the host puts at height 0 (the probe's floor lies
		// 0.3 m below its room's origin, so the standing room puts the hands near 1.5 m)
		if (pose_y[0] < 1.2f || pose_y[0] > 1.7f || pose_y[1] < 1.2f || pose_y[1] > 1.7f) {
			return "the hands are not at the height that the probe's script and floor give";
		}
		if (!grab_active || !pull_active) {
			return "the grab or the trigger action never became active";
		}
		if (!grab_seen) {
			return "the grab action (left grip click) never fired";
		}
		if (pull_max < 0.7f || pull_max > 0.8f) {
			return "the trigger pull action did not reach the scripted 0.75";
		}
		if (!click_seen) {
			return "the trigger click action never fired";
		}
		if (!stick_seen || stick_max < 0.4f || stick_max > 0.6f) {
			return "the stick or trackpad action did not reach the scripted 0.5";
		}
		if (touch && !a_seen) {
			return "the A button action never fired";
		}
		return nullptr;
	}
};

// === OpenGL, as Google Earth VR uses it ===
//
// A hidden window, a context of OpenGL 3.2 with the compatibility profile (the attributes that Earth VR passes), one
// texture with both eyes side by side and a program of GLSL 1.10 that draws the changing rows. GL rows go up from the
// bottom: the upper half of the picture is the rows from height / 2 up.

typedef HGLRC(WINAPI* PFN_wglCreateContextAttribsARB)(HDC, HGLRC, const int*);
typedef void(APIENTRY* PFN_glGenObjects)(GLsizei, GLuint*);
typedef void(APIENTRY* PFN_glBindTarget)(GLenum, GLuint);
typedef void(APIENTRY* PFN_glFramebufferTexture2D)(GLenum, GLenum, GLenum, GLuint, GLint);
typedef GLenum(APIENTRY* PFN_glCheckFramebufferStatus)(GLenum);
typedef void(APIENTRY* PFN_glBindVertexArray)(GLuint);
typedef void(APIENTRY* PFN_glBufferData)(GLenum, ptrdiff_t, const void*, GLenum);
typedef void(APIENTRY* PFN_glVertexAttribPointer)(GLuint, GLint, GLenum, GLboolean, GLsizei, const void*);
typedef void(APIENTRY* PFN_glEnableVertexAttribArray)(GLuint);
typedef GLuint(APIENTRY* PFN_glCreateShader)(GLenum);
typedef void(APIENTRY* PFN_glShaderSource)(GLuint, GLsizei, const char* const*, const GLint*);
typedef void(APIENTRY* PFN_glCompileShader)(GLuint);
typedef void(APIENTRY* PFN_glGetShaderiv)(GLuint, GLenum, GLint*);
typedef void(APIENTRY* PFN_glGetShaderInfoLog)(GLuint, GLsizei, GLsizei*, char*);
typedef GLuint(APIENTRY* PFN_glCreateProgram)();
typedef void(APIENTRY* PFN_glAttachShader)(GLuint, GLuint);
typedef void(APIENTRY* PFN_glBindAttribLocation)(GLuint, GLuint, const char*);
typedef void(APIENTRY* PFN_glLinkProgram)(GLuint);
typedef void(APIENTRY* PFN_glGetProgramiv)(GLuint, GLenum, GLint*);
typedef void(APIENTRY* PFN_glUseProgram)(GLuint);
typedef GLint(APIENTRY* PFN_glGetUniformLocation)(GLuint, const char*);
typedef void(APIENTRY* PFN_glUniform4f)(GLint, GLfloat, GLfloat, GLfloat, GLfloat);

struct GLGame {
	HWND window = nullptr;
	HDC dc = nullptr;
	HGLRC context = nullptr;
	GLuint texture = 0, framebuffer = 0, vao = 0, buffer = 0, program = 0;
	GLint color = -1;
	uint32_t width = 0, height = 0;

	PFN_glGenObjects GenFramebuffers = nullptr, GenVertexArrays = nullptr, GenBuffers = nullptr;
	PFN_glBindTarget BindFramebuffer = nullptr, BindBuffer = nullptr;
	PFN_glFramebufferTexture2D FramebufferTexture2D = nullptr;
	PFN_glCheckFramebufferStatus CheckFramebufferStatus = nullptr;
	PFN_glBindVertexArray BindVertexArray = nullptr;
	PFN_glBufferData BufferData = nullptr;
	PFN_glVertexAttribPointer VertexAttribPointer = nullptr;
	PFN_glEnableVertexAttribArray EnableVertexAttribArray = nullptr;
	PFN_glCreateShader CreateShader = nullptr;
	PFN_glShaderSource ShaderSource = nullptr;
	PFN_glCompileShader CompileShader = nullptr;
	PFN_glGetShaderiv GetShaderiv = nullptr;
	PFN_glGetShaderInfoLog GetShaderInfoLog = nullptr;
	PFN_glCreateProgram CreateProgram = nullptr;
	PFN_glAttachShader AttachShader = nullptr;
	PFN_glBindAttribLocation BindAttribLocation = nullptr;
	PFN_glLinkProgram LinkProgram = nullptr;
	PFN_glGetProgramiv GetProgramiv = nullptr;
	PFN_glUseProgram UseProgram = nullptr;
	PFN_glGetUniformLocation GetUniformLocation = nullptr;
	PFN_glUniform4f Uniform4f = nullptr;

	template <typename T>
	bool load(T& function, const char* name)
	{
		function = reinterpret_cast<T>(wglGetProcAddress(name));
		if (!function) {
			say("no OpenGL function %s", name);
		}
		return function != nullptr;
	}

	GLuint shader(GLenum type, const char* source)
	{
		const GLuint id = CreateShader(type);
		ShaderSource(id, 1, &source, nullptr);
		CompileShader(id);
		GLint ok = 0;
		GetShaderiv(id, 0x8B81 /* GL_COMPILE_STATUS */, &ok);
		if (!ok) {
			char log[1024] = {};
			GetShaderInfoLog(id, sizeof(log), nullptr, log);
			say("a shader of GLSL 1.10 does not compile: %s", log);
			return 0;
		}
		return id;
	}

	// The eye's picture: the upper half has the eye's color (blue for the left eye, orange for the right), the lower half
	// is nearly black
	const char* setup(uint32_t eye_width, uint32_t eye_height)
	{
		width = eye_width;
		height = eye_height;
		WNDCLASSA window_class{};
		window_class.lpfnWndProc = DefWindowProcA;
		window_class.hInstance = GetModuleHandleA(nullptr);
		window_class.lpszClassName = "openvr_smoke_gl";
		RegisterClassA(&window_class);
		window = CreateWindowA("openvr_smoke_gl", "openvr_smoke", WS_OVERLAPPEDWINDOW, 0, 0, 64, 64, nullptr, nullptr, window_class.hInstance, nullptr);
		dc = window ? GetDC(window) : nullptr;
		if (!dc) {
			return "a window for OpenGL";
		}
		PIXELFORMATDESCRIPTOR format{};
		format.nSize = sizeof(format);
		format.nVersion = 1;
		format.dwFlags = PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER;
		format.iPixelType = PFD_TYPE_RGBA;
		format.cColorBits = 32;
		format.cDepthBits = 24;
		const int chosen = ChoosePixelFormat(dc, &format);
		if (!chosen || !SetPixelFormat(dc, chosen, &format)) {
			return "a pixel format for OpenGL";
		}
		HGLRC legacy = wglCreateContext(dc);
		if (!legacy || !wglMakeCurrent(dc, legacy)) {
			return "a first OpenGL context";
		}
		auto create = reinterpret_cast<PFN_wglCreateContextAttribsARB>(wglGetProcAddress("wglCreateContextAttribsARB"));
		// WGL_CONTEXT_MAJOR_VERSION_ARB 3, WGL_CONTEXT_MINOR_VERSION_ARB 2, WGL_CONTEXT_FLAGS_ARB 0,
		// WGL_CONTEXT_PROFILE_MASK_ARB WGL_CONTEXT_COMPATIBILITY_PROFILE_BIT_ARB
		const int attributes[] = { 0x2091, 3, 0x2092, 2, 0x2094, 0, 0x9126, 2, 0 };
		context = create ? create(dc, nullptr, attributes) : nullptr;
		wglMakeCurrent(nullptr, nullptr);
		wglDeleteContext(legacy);
		if (!context || !wglMakeCurrent(dc, context)) {
			return "an OpenGL 3.2 context with the compatibility profile";
		}
		say("OpenGL %s", reinterpret_cast<const char*>(glGetString(GL_VERSION)));
		if (!load(GenFramebuffers, "glGenFramebuffers") || !load(GenVertexArrays, "glGenVertexArrays") || !load(GenBuffers, "glGenBuffers")
		    || !load(BindFramebuffer, "glBindFramebuffer") || !load(BindBuffer, "glBindBuffer") || !load(FramebufferTexture2D, "glFramebufferTexture2D")
		    || !load(CheckFramebufferStatus, "glCheckFramebufferStatus") || !load(BindVertexArray, "glBindVertexArray") || !load(BufferData, "glBufferData")
		    || !load(VertexAttribPointer, "glVertexAttribPointer") || !load(EnableVertexAttribArray, "glEnableVertexAttribArray")
		    || !load(CreateShader, "glCreateShader") || !load(ShaderSource, "glShaderSource") || !load(CompileShader, "glCompileShader")
		    || !load(GetShaderiv, "glGetShaderiv") || !load(GetShaderInfoLog, "glGetShaderInfoLog") || !load(CreateProgram, "glCreateProgram")
		    || !load(AttachShader, "glAttachShader") || !load(BindAttribLocation, "glBindAttribLocation") || !load(LinkProgram, "glLinkProgram")
		    || !load(GetProgramiv, "glGetProgramiv") || !load(UseProgram, "glUseProgram") || !load(GetUniformLocation, "glGetUniformLocation")
		    || !load(Uniform4f, "glUniform4f")) {
			return "the OpenGL functions";
		}

		// Both eyes side by side in one texture, as Earth VR submits them
		std::vector<uint8_t> picture(static_cast<size_t>(width) * 2 * height * 4);
		for (uint32_t y = 0; y < height; y++) {
			for (uint32_t x = 0; x < width * 2; x++) {
				uint8_t* out = &picture[(static_cast<size_t>(y) * width * 2 + x) * 4];
				const bool upper = y >= height / 2, left = x < width;
				out[0] = upper ? (left ? 26 : 230) : 15;
				out[1] = upper ? 128 : 15;
				out[2] = upper ? (left ? 230 : 26) : 15;
				out[3] = 255;
			}
		}
		glGenTextures(1, &texture);
		glBindTexture(GL_TEXTURE_2D, texture);
		glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
		glTexImage2D(GL_TEXTURE_2D, 0, 0x8058 /* GL_RGBA8 */, width * 2, height, 0, GL_RGBA, GL_UNSIGNED_BYTE, picture.data());
		GenFramebuffers(1, &framebuffer);
		BindFramebuffer(0x8D40 /* GL_FRAMEBUFFER */, framebuffer);
		FramebufferTexture2D(0x8D40, 0x8CE0 /* GL_COLOR_ATTACHMENT0 */, GL_TEXTURE_2D, texture, 0);
		if (CheckFramebufferStatus(0x8D40) != 0x8CD5 /* GL_FRAMEBUFFER_COMPLETE */) {
			return "a framebuffer for the eye texture";
		}

		const GLuint vertex = shader(0x8B31 /* GL_VERTEX_SHADER */,
		    "#version 110\n"
		    "attribute vec2 aPosition;\n"
		    "varying vec2 vPosition;\n"
		    "void main() { vPosition = aPosition; gl_Position = vec4(aPosition, 0.0, 1.0); }\n");
		const GLuint fragment = shader(0x8B30 /* GL_FRAGMENT_SHADER */,
		    "#version 110\n"
		    "uniform vec4 uColor;\n"
		    "varying vec2 vPosition;\n"
		    "void main() { gl_FragColor = uColor; }\n");
		if (!vertex || !fragment) {
			return "the shaders of GLSL 1.10";
		}
		program = CreateProgram();
		AttachShader(program, vertex);
		AttachShader(program, fragment);
		BindAttribLocation(program, 0, "aPosition");
		LinkProgram(program);
		GLint linked = 0;
		GetProgramiv(program, 0x8B82 /* GL_LINK_STATUS */, &linked);
		if (!linked) {
			return "the program of GLSL 1.10";
		}
		color = GetUniformLocation(program, "uColor");
		const float quad[] = { -1, -1, 1, -1, -1, 1, 1, 1 };
		GenVertexArrays(1, &vao);
		BindVertexArray(vao);
		GenBuffers(1, &buffer);
		BindBuffer(0x8892 /* GL_ARRAY_BUFFER */, buffer);
		BufferData(0x8892, sizeof(quad), quad, 0x88E4 /* GL_STATIC_DRAW */);
		VertexAttribPointer(0, 2, GL_FLOAT, GL_FALSE, 0, nullptr);
		EnableVertexAttribArray(0);
		BindFramebuffer(0x8D40, 0);
		return glGetError() == GL_NO_ERROR ? nullptr : "an OpenGL error while setting up";
	}

	// The upper rows of each eye change in each frame, drawn by the program of GLSL 1.10
	void draw(float shade, uint32_t rows)
	{
		BindFramebuffer(0x8D40, framebuffer);
		BindVertexArray(vao);
		UseProgram(program);
		for (int eye = 0; eye < 2; eye++) {
			glViewport(eye * width, height - rows, width, rows);
			Uniform4f(color, eye == 0 ? 0.1f : 0.9f, 0.2f + 0.6f * shade, eye == 0 ? 0.9f : 0.1f, 1.0f);
			glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
		}
		UseProgram(0);
		BindVertexArray(0);
		BindFramebuffer(0x8D40, 0);
	}

	void close()
	{
		wglMakeCurrent(nullptr, nullptr);
		if (context) {
			wglDeleteContext(context);
		}
		if (window) {
			ReleaseDC(window, dc);
			DestroyWindow(window);
		}
	}
};

// The application types that --app-type names
bool app_type_named(const char* name, vr::EVRApplicationType* type)
{
	const std::pair<const char*, vr::EVRApplicationType> types[] = {
		{ "watchdog", vr::VRApplication_SteamWatchdog },
		{ "background", vr::VRApplication_Background },
		{ "utility", vr::VRApplication_Utility },
		{ "overlay", vr::VRApplication_Overlay },
		{ "other", vr::VRApplication_Other },
	};
	for (const auto& [known, value] : types) {
		if (!std::strcmp(name, known)) {
			*type = value;
			return true;
		}
	}
	return false;
}

// === Vulkan, as a Vulkan game draws ===

template <typename T>
T vk_struct(VkStructureType type)
{
	T value{};
	value.sType = type;
	return value;
}

struct VulkanGame {
	PFN_vkGetInstanceProcAddr getInstanceProcAddr = nullptr;
	PFN_vkGetDeviceProcAddr getDeviceProcAddr = nullptr;
	PFN_vkWaitForFences waitForFences = nullptr;
	PFN_vkResetFences resetFences = nullptr;
	PFN_vkResetCommandBuffer resetCommandBuffer = nullptr;
	PFN_vkBeginCommandBuffer beginCommandBuffer = nullptr;
	PFN_vkEndCommandBuffer endCommandBuffer = nullptr;
	PFN_vkCmdBeginRenderPass cmdBeginRenderPass = nullptr;
	PFN_vkCmdEndRenderPass cmdEndRenderPass = nullptr;
	PFN_vkCmdClearAttachments cmdClearAttachments = nullptr;
	PFN_vkQueueSubmit queueSubmit = nullptr;
	PFN_vkDeviceWaitIdle deviceWaitIdle = nullptr;
	VkInstance instance = VK_NULL_HANDLE;
	VkPhysicalDevice physical = VK_NULL_HANDLE;
	VkDevice device = VK_NULL_HANDLE;
	VkQueue queue = VK_NULL_HANDLE;
	VkRenderPass render_pass = VK_NULL_HANDLE;
	VkImage images[2] = {};
	VkFramebuffer framebuffers[2] = {};
	VkCommandBuffer commands[3] = {};
	VkFence fences[3] = {};
	uint32_t width = 0, height = 0;
	VkFormat format = VK_FORMAT_R8G8B8A8_UNORM;
	VkSampleCountFlagBits samples = VK_SAMPLE_COUNT_1_BIT;

	// The space-separated names that the runtime asks for, kept in `store` for the pointers in `names`
	static void split(const std::string& text, std::vector<std::string>& store, std::vector<const char*>& names)
	{
		std::istringstream words(text);
		for (std::string word; words >> word;)
			store.push_back(word);
		for (const std::string& word : store)
			names.push_back(word.c_str());
	}

	const char* setup(vr::IVRSystem* system, vr::IVRCompositor* compositor, uint32_t eye_width, uint32_t eye_height, bool bgra, uint32_t sample_count)
	{
		width = eye_width;
		height = eye_height;
		format = bgra ? VK_FORMAT_B8G8R8A8_UNORM : VK_FORMAT_R8G8B8A8_UNORM;
		samples = static_cast<VkSampleCountFlagBits>(sample_count);
		HMODULE module = LoadLibraryA("vulkan-1.dll");
		if (!module)
			return "LoadLibrary(vulkan-1.dll)";
		getInstanceProcAddr = reinterpret_cast<PFN_vkGetInstanceProcAddr>(reinterpret_cast<void*>(GetProcAddress(module, "vkGetInstanceProcAddr")));

		char extensions[1024] = {};
		compositor->GetVulkanInstanceExtensionsRequired(extensions, sizeof(extensions));
		say("the runtime asks for Vulkan instance extensions \"%s\"", extensions);
		std::vector<std::string> instance_store, device_store;
		std::vector<const char*> instance_names, device_names;
		split(extensions, instance_store, instance_names);
		auto app = vk_struct<VkApplicationInfo>(VK_STRUCTURE_TYPE_APPLICATION_INFO);
		app.pApplicationName = "openvr_smoke";
		app.apiVersion = VK_API_VERSION_1_1;
		auto instance_info = vk_struct<VkInstanceCreateInfo>(VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO);
		instance_info.pApplicationInfo = &app;
		instance_info.enabledExtensionCount = static_cast<uint32_t>(instance_names.size());
		instance_info.ppEnabledExtensionNames = instance_names.data();
		auto create_instance = reinterpret_cast<PFN_vkCreateInstance>(getInstanceProcAddr(VK_NULL_HANDLE, "vkCreateInstance"));
		if (create_instance(&instance_info, nullptr, &instance) != VK_SUCCESS)
			return "vkCreateInstance";

		// The device that the runtime renders on, as a game asks for it
		uint64_t output = 0;
		system->GetOutputDevice(&output, vr::TextureType_Vulkan, reinterpret_cast<VkInstance_T*>(instance));
		physical = reinterpret_cast<VkPhysicalDevice>(output);
		if (physical == VK_NULL_HANDLE)
			return "GetOutputDevice(TextureType_Vulkan)";
		compositor->GetVulkanDeviceExtensionsRequired(reinterpret_cast<VkPhysicalDevice_T*>(physical), extensions, sizeof(extensions));
		say("the runtime asks for Vulkan device extensions \"%s\"", extensions);
		split(extensions, device_store, device_names);
		float priority = 1.0f;
		auto queue_info = vk_struct<VkDeviceQueueCreateInfo>(VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO);
		queue_info.queueCount = 1;
		queue_info.pQueuePriorities = &priority;
		auto device_info = vk_struct<VkDeviceCreateInfo>(VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO);
		device_info.queueCreateInfoCount = 1;
		device_info.pQueueCreateInfos = &queue_info;
		device_info.enabledExtensionCount = static_cast<uint32_t>(device_names.size());
		device_info.ppEnabledExtensionNames = device_names.data();
		auto create_device = reinterpret_cast<PFN_vkCreateDevice>(getInstanceProcAddr(instance, "vkCreateDevice"));
		auto memory_properties = reinterpret_cast<PFN_vkGetPhysicalDeviceMemoryProperties>(getInstanceProcAddr(instance, "vkGetPhysicalDeviceMemoryProperties"));
		getDeviceProcAddr = reinterpret_cast<PFN_vkGetDeviceProcAddr>(getInstanceProcAddr(instance, "vkGetDeviceProcAddr"));
		if (create_device(physical, &device_info, nullptr, &device) != VK_SUCCESS)
			return "vkCreateDevice";
#define DEVICE(name) auto name = reinterpret_cast<PFN_##name>(getDeviceProcAddr(device, #name))
		DEVICE(vkGetDeviceQueue);
		DEVICE(vkCreateImage);
		DEVICE(vkGetImageMemoryRequirements);
		DEVICE(vkAllocateMemory);
		DEVICE(vkBindImageMemory);
		DEVICE(vkCreateImageView);
		DEVICE(vkCreateRenderPass);
		DEVICE(vkCreateFramebuffer);
		DEVICE(vkCreateCommandPool);
		DEVICE(vkAllocateCommandBuffers);
		DEVICE(vkCreateFence);
#undef DEVICE
		waitForFences = reinterpret_cast<PFN_vkWaitForFences>(getDeviceProcAddr(device, "vkWaitForFences"));
		resetFences = reinterpret_cast<PFN_vkResetFences>(getDeviceProcAddr(device, "vkResetFences"));
		resetCommandBuffer = reinterpret_cast<PFN_vkResetCommandBuffer>(getDeviceProcAddr(device, "vkResetCommandBuffer"));
		beginCommandBuffer = reinterpret_cast<PFN_vkBeginCommandBuffer>(getDeviceProcAddr(device, "vkBeginCommandBuffer"));
		endCommandBuffer = reinterpret_cast<PFN_vkEndCommandBuffer>(getDeviceProcAddr(device, "vkEndCommandBuffer"));
		cmdBeginRenderPass = reinterpret_cast<PFN_vkCmdBeginRenderPass>(getDeviceProcAddr(device, "vkCmdBeginRenderPass"));
		cmdEndRenderPass = reinterpret_cast<PFN_vkCmdEndRenderPass>(getDeviceProcAddr(device, "vkCmdEndRenderPass"));
		cmdClearAttachments = reinterpret_cast<PFN_vkCmdClearAttachments>(getDeviceProcAddr(device, "vkCmdClearAttachments"));
		queueSubmit = reinterpret_cast<PFN_vkQueueSubmit>(getDeviceProcAddr(device, "vkQueueSubmit"));
		deviceWaitIdle = reinterpret_cast<PFN_vkDeviceWaitIdle>(getDeviceProcAddr(device, "vkDeviceWaitIdle"));
		vkGetDeviceQueue(device, 0, 0, &queue);

		// OpenVR takes the image in TRANSFER_SRC_OPTIMAL
		VkAttachmentDescription attachment{};
		attachment.format = format;
		attachment.samples = samples;
		attachment.loadOp = VK_ATTACHMENT_LOAD_OP_CLEAR;
		attachment.storeOp = VK_ATTACHMENT_STORE_OP_STORE;
		attachment.stencilLoadOp = VK_ATTACHMENT_LOAD_OP_DONT_CARE;
		attachment.stencilStoreOp = VK_ATTACHMENT_STORE_OP_DONT_CARE;
		attachment.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
		attachment.finalLayout = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL;
		VkAttachmentReference reference{ 0, VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL };
		VkSubpassDescription subpass{};
		subpass.pipelineBindPoint = VK_PIPELINE_BIND_POINT_GRAPHICS;
		subpass.colorAttachmentCount = 1;
		subpass.pColorAttachments = &reference;
		auto pass_info = vk_struct<VkRenderPassCreateInfo>(VK_STRUCTURE_TYPE_RENDER_PASS_CREATE_INFO);
		pass_info.attachmentCount = 1;
		pass_info.pAttachments = &attachment;
		pass_info.subpassCount = 1;
		pass_info.pSubpasses = &subpass;
		if (vkCreateRenderPass(device, &pass_info, nullptr, &render_pass) != VK_SUCCESS)
			return "vkCreateRenderPass";

		VkPhysicalDeviceMemoryProperties memory{};
		memory_properties(physical, &memory);
		for (int eye = 0; eye < 2; eye++) {
			auto image_info = vk_struct<VkImageCreateInfo>(VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO);
			image_info.imageType = VK_IMAGE_TYPE_2D;
			image_info.format = format;
			image_info.extent = { width, height, 1 };
			image_info.mipLevels = 1;
			image_info.arrayLayers = 1;
			image_info.samples = samples;
			image_info.tiling = VK_IMAGE_TILING_OPTIMAL;
			image_info.usage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_SAMPLED_BIT;
			if (vkCreateImage(device, &image_info, nullptr, &images[eye]) != VK_SUCCESS)
				return "vkCreateImage of an eye";
			VkMemoryRequirements requirements{};
			vkGetImageMemoryRequirements(device, images[eye], &requirements);
			auto allocate = vk_struct<VkMemoryAllocateInfo>(VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO);
			allocate.allocationSize = requirements.size;
			for (uint32_t type = 0; type < memory.memoryTypeCount; type++) {
				if ((requirements.memoryTypeBits & (1u << type)) && (memory.memoryTypes[type].propertyFlags & VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)) {
					allocate.memoryTypeIndex = type;
					break;
				}
			}
			VkDeviceMemory image_memory = VK_NULL_HANDLE;
			if (vkAllocateMemory(device, &allocate, nullptr, &image_memory) != VK_SUCCESS || vkBindImageMemory(device, images[eye], image_memory, 0) != VK_SUCCESS)
				return "the memory of an eye";
			auto view_info = vk_struct<VkImageViewCreateInfo>(VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO);
			view_info.image = images[eye];
			view_info.viewType = VK_IMAGE_VIEW_TYPE_2D;
			view_info.format = format;
			view_info.subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 };
			VkImageView view = VK_NULL_HANDLE;
			auto framebuffer_info = vk_struct<VkFramebufferCreateInfo>(VK_STRUCTURE_TYPE_FRAMEBUFFER_CREATE_INFO);
			framebuffer_info.renderPass = render_pass;
			framebuffer_info.attachmentCount = 1;
			framebuffer_info.pAttachments = &view;
			framebuffer_info.width = width;
			framebuffer_info.height = height;
			framebuffer_info.layers = 1;
			if (vkCreateImageView(device, &view_info, nullptr, &view) != VK_SUCCESS || vkCreateFramebuffer(device, &framebuffer_info, nullptr, &framebuffers[eye]) != VK_SUCCESS)
				return "the framebuffer of an eye";
		}
		auto pool_info = vk_struct<VkCommandPoolCreateInfo>(VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO);
		pool_info.flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT;
		VkCommandPool pool = VK_NULL_HANDLE;
		vkCreateCommandPool(device, &pool_info, nullptr, &pool);
		auto buffer_info = vk_struct<VkCommandBufferAllocateInfo>(VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO);
		buffer_info.commandPool = pool;
		buffer_info.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY;
		buffer_info.commandBufferCount = 3;
		if (vkAllocateCommandBuffers(device, &buffer_info, commands) != VK_SUCCESS)
			return "vkAllocateCommandBuffers";
		for (VkFence& fence : fences) {
			auto fence_info = vk_struct<VkFenceCreateInfo>(VK_STRUCTURE_TYPE_FENCE_CREATE_INFO);
			fence_info.flags = VK_FENCE_CREATE_SIGNALED_BIT;
			vkCreateFence(device, &fence_info, nullptr, &fence);
		}
		return nullptr;
	}

	// Both eyes of one frame: black, a gray band at the left edge, the eye's color in a block of the upper half
	void draw(uint64_t frame, float shade)
	{
		const uint32_t slot = static_cast<uint32_t>(frame % 3);
		waitForFences(device, 1, &fences[slot], VK_TRUE, 2000000000ull);
		resetFences(device, 1, &fences[slot]);
		resetCommandBuffer(commands[slot], 0);
		auto begin_info = vk_struct<VkCommandBufferBeginInfo>(VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO);
		begin_info.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
		beginCommandBuffer(commands[slot], &begin_info);
		for (int eye = 0; eye < 2; eye++) {
			VkClearValue black{};
			black.color = { { 0.0f, 0.0f, 0.0f, 1.0f } };
			auto pass = vk_struct<VkRenderPassBeginInfo>(VK_STRUCTURE_TYPE_RENDER_PASS_BEGIN_INFO);
			pass.renderPass = render_pass;
			pass.framebuffer = framebuffers[eye];
			pass.renderArea = { { 0, 0 }, { width, height } };
			pass.clearValueCount = 1;
			pass.pClearValues = &black;
			cmdBeginRenderPass(commands[slot], &pass, VK_SUBPASS_CONTENTS_INLINE);
			VkClearAttachment band{};
			band.aspectMask = VK_IMAGE_ASPECT_COLOR_BIT;
			band.clearValue.color = { { 0.16f, 0.16f, 0.16f, 1.0f } };
			VkClearRect band_rect{ { { 0, 0 }, { std::max(1u, width / 16), height } }, 0, 1 };
			cmdClearAttachments(commands[slot], 1, &band, 1, &band_rect);
			VkClearAttachment block = band;
			block.clearValue.color = { { eye == 0 ? 0.1f : 0.9f, 0.2f + 0.6f * shade, eye == 0 ? 0.9f : 0.1f, 1.0f } };
			VkClearRect block_rect{ { { static_cast<int32_t>(width / 4), static_cast<int32_t>(height / 8) }, { width / 2, height / 4 } }, 0, 1 };
			cmdClearAttachments(commands[slot], 1, &block, 1, &block_rect);
			cmdEndRenderPass(commands[slot]);
		}
		endCommandBuffer(commands[slot]);
		auto submit = vk_struct<VkSubmitInfo>(VK_STRUCTURE_TYPE_SUBMIT_INFO);
		submit.commandBufferCount = 1;
		submit.pCommandBuffers = &commands[slot];
		queueSubmit(queue, 1, &submit, fences[slot]);
	}

	vr::VRVulkanTextureData_t texture(int eye) const
	{
		vr::VRVulkanTextureData_t data{};
		data.m_nImage = reinterpret_cast<uint64_t>(images[eye]);
		data.m_pDevice = reinterpret_cast<VkDevice_T*>(device);
		data.m_pPhysicalDevice = reinterpret_cast<VkPhysicalDevice_T*>(physical);
		data.m_pInstance = reinterpret_cast<VkInstance_T*>(instance);
		data.m_pQueue = reinterpret_cast<VkQueue_T*>(queue);
		data.m_nQueueFamilyIndex = 0;
		data.m_nWidth = width;
		data.m_nHeight = height;
		data.m_nFormat = format;
		data.m_nSampleCount = samples;
		return data;
	}
};

struct InitCall {
	vr::EVRApplicationType type;
	vr::EVRInitError error;
	bool system;
};

DWORD WINAPI init_as(void* data)
{
	auto* call = static_cast<InitCall*>(data);
	call->system = vr::VR_Init(&call->error, call->type) != nullptr;
	return 0;
}

// VR_Init with a type that the runtime does not run: it must return an error, not a system, and not stop in a message
// box. The call runs on a thread of its own, so a box on it cannot keep this thread from the verdict.
int refused_type(vr::EVRApplicationType type)
{
	InitCall call{ type, vr::VRInitError_None, false };
	HANDLE thread = CreateThread(nullptr, 0, init_as, &call, 0, nullptr);
	if (!thread) {
		return fail("no thread for VR_Init");
	}
	if (WaitForSingleObject(thread, 10000) != WAIT_OBJECT_0) {
		say("FAIL VR_Init with application type %d did not return in 10 s: the runtime shows a message box", type);
		std::fflush(stdout);
		// The box holds the other thread: end the whole process, box and all
		ExitProcess(1);
	}
	CloseHandle(thread);
	if (call.system || call.error == vr::VRInitError_None) {
		return fail("VR_Init started an application type that OpenComposite does not run");
	}
	say("VR_Init with application type %d returned error %d (%s)", type, call.error, vr::VR_GetVRInitErrorAsSymbol(call.error));
	vr::VR_Shutdown();
	say("PASS");
	return 0;
}

} // namespace

int main(int argc, char** argv)
{
	double seconds = 15;
	bool expect_input = false, load_only = false, no_input = false, trace_poses = false, with_overlay = false, with_gl = false, with_vulkan = false,
	     with_threads = false, with_mailbox = false, with_skybox = false;
	uint32_t sample_count = 1;
	// The eye textures' share of the recommended size: Serious Sam VR renders at 1.118 times it
	double scale = 1.0;
	std::string actions_mode;
	float expect_hz = 0.0f;
	bool other_type = false;
	vr::EVRApplicationType app_type = vr::VRApplication_Scene;
	DXGI_FORMAT texture_format = DXGI_FORMAT_R8G8B8A8_UNORM, view_format = DXGI_FORMAT_R8G8B8A8_UNORM;
	for (int i = 1; i < argc; i++) {
		if (!std::strcmp(argv[i], "--seconds") && i + 1 < argc) {
			seconds = std::atof(argv[++i]);
		} else if (!std::strcmp(argv[i], "--expect-input")) {
			expect_input = true;
		} else if (!std::strcmp(argv[i], "--expect-hz") && i + 1 < argc) {
			expect_hz = static_cast<float>(std::atof(argv[++i]));
		} else if (!std::strcmp(argv[i], "--actions") && i + 1 < argc) {
			actions_mode = argv[++i];
			if (actions_mode != "touch" && actions_mode != "vive" && actions_mode != "both") {
				std::fprintf(stderr, "--actions takes touch, vive or both\n");
				return 2;
			}
		} else if (!std::strcmp(argv[i], "--no-input")) {
			no_input = true;
		} else if (!std::strcmp(argv[i], "--trace-poses")) {
			trace_poses = true;
		} else if (!std::strcmp(argv[i], "--overlay")) {
			with_overlay = true;
		} else if (!std::strcmp(argv[i], "--threads")) {
			with_threads = true;
		} else if (!std::strcmp(argv[i], "--mailbox")) {
			with_mailbox = true;
		} else if (!std::strcmp(argv[i], "--skybox")) {
			with_skybox = true;
		} else if (!std::strcmp(argv[i], "--gl")) {
			with_gl = true;
		} else if (!std::strcmp(argv[i], "--vulkan")) {
			with_vulkan = true;
		} else if (!std::strcmp(argv[i], "--samples") && i + 1 < argc) {
			sample_count = static_cast<uint32_t>(std::atoi(argv[++i]));
			if (sample_count != 1 && sample_count != 2 && sample_count != 4) {
				std::fprintf(stderr, "--samples takes 1, 2 or 4\n");
				return 2;
			}
		} else if (!std::strcmp(argv[i], "--load-only")) {
			load_only = true;
		} else if (!std::strcmp(argv[i], "--app-type") && i + 1 < argc) {
			if (!app_type_named(argv[++i], &app_type)) {
				std::fprintf(stderr, "--app-type takes watchdog, background, utility, overlay or other\n");
				return 2;
			}
			other_type = true;
		} else if (!std::strcmp(argv[i], "--format") && i + 1 < argc) {
			const char* name = argv[++i];
			if (!std::strcmp(name, "rgba")) {
				texture_format = view_format = DXGI_FORMAT_R8G8B8A8_UNORM;
			} else if (!std::strcmp(name, "bgra")) {
				texture_format = view_format = DXGI_FORMAT_B8G8R8A8_UNORM;
			} else if (!std::strcmp(name, "bgra-typeless")) {
				texture_format = DXGI_FORMAT_B8G8R8A8_TYPELESS;
				view_format = DXGI_FORMAT_B8G8R8A8_UNORM;
			} else {
				std::fprintf(stderr, "--format takes rgba, bgra or bgra-typeless\n");
				return 2;
			}
		} else if (!std::strcmp(argv[i], "--scale") && i + 1 < argc) {
			scale = std::atof(argv[++i]);
			if (!(scale >= 0.25 && scale <= 2.0)) {
				std::fprintf(stderr, "--scale takes a share of the recommended size from 0.25 to 2\n");
				return 2;
			}
		} else if (!std::strcmp(argv[i], "--runtime") && i + 1 < argc) {
			g_runtime_path = argv[++i];
			g_runtime_given = true;
		} else {
			std::fprintf(stderr, "usage: openvr_smoke.exe [--seconds N] [--expect-input] [--no-input] [--actions MODE] [--expect-hz N] [--overlay] [--format F] [--scale S] [--threads] [--mailbox] [--skybox] [--gl | --vulkan [--samples N]] [--load-only --runtime DIR] [--app-type TYPE [--runtime DIR]]\n");
			return 2;
		}
	}

	// The legacy controller state would load OpenComposite's own empty manifest: with a manifest of the program's own
	// the legacy reads stay out
	if (!actions_mode.empty()) {
		no_input = true;
	}
	if (load_only) {
		if (!g_runtime_given) {
			return fail("--load-only needs --runtime");
		}
		if (load_runtime() != vr::VRInitError_None) {
			return fail("the runtime does not load");
		}
		say("PASS");
		return 0;
	}
	if (other_type) {
		return refused_type(app_type);
	}

	if (!vr::VR_IsRuntimeInstalled()) {
		return fail("no OpenVR runtime in the path file");
	}
	vr::EVRInitError error = vr::VRInitError_None;
	vr::IVRSystem* system = vr::VR_Init(&error, vr::VRApplication_Scene);
	if (error != vr::VRInitError_None || !system) {
		say("VR_Init failed: %s", vr::VR_GetVRInitErrorAsSymbol(error));
		return fail("VR_Init");
	}
	vr::IVRCompositor* compositor = vr::VRCompositor();
	if (!compositor) {
		return fail("no compositor");
	}
	say("initialised, runtime %s", g_runtime_path.c_str());
	// Patch 0018: IVRSystem_009 (OpenVR 0.9.12) uses a 32-byte VREvent_t without a size parameter.
	// Verify PollNextEvent and PollNextEventWithPose do not write past byte 32. SteamVR 2.x no longer
	// exposes IVRSystem_009, so require it only for non-SteamVR runtimes (OpenComposite) and still
	// run the canary check whenever a runtime provides it.
	{
		std::string lower_runtime = g_runtime_path;
		for (char& ch : lower_runtime) {
			if (ch >= 'A' && ch <= 'Z') {
				ch = static_cast<char>(ch - 'A' + 'a');
			}
		}
		const bool is_steamvr = lower_runtime.find("steamvr") != std::string::npos;
		vr::EVRInitError sys009_err = vr::VRInitError_None;
		void** fn009 = static_cast<void**>(VR_GetGenericInterface("FnTable:IVRSystem_009", &sys009_err));
		if (!fn009 || sys009_err != vr::VRInitError_None) {
			if (!is_steamvr) {
				return fail("runtime lacks FnTable:IVRSystem_009");
			}
		} else {
			typedef bool (*PFN_PollNextEvent_009)(void*);
			typedef bool (*PFN_PollNextEventWithPose_009)(vr::ETrackingUniverseOrigin, void*, vr::TrackedDevicePose_t*);
			auto poll009 = reinterpret_cast<PFN_PollNextEvent_009>(fn009[26]);
			auto poll_pose009 = reinterpret_cast<PFN_PollNextEventWithPose_009>(fn009[27]);
			struct GuardedEvent009 {
				uint8_t event[32];
				uint64_t canary[4];
			};
			const uint64_t magic = 0xDEADBEEFCAFEBABEULL;
			GuardedEvent009 box;
			std::memset(box.event, 0xAA, sizeof(box.event));
			for (uint64_t& c : box.canary) {
				c = magic;
			}
			poll009(box.event);
			for (uint64_t c : box.canary) {
				if (c != magic) {
					return fail("IVRSystem_009::PollNextEvent overwrote past the 32-byte OpenVR 0.9.12 VREvent_t");
				}
			}
			std::memset(box.event, 0xAA, sizeof(box.event));
			vr::TrackedDevicePose_t pose009{};
			poll_pose009(vr::TrackingUniverseStanding, box.event, &pose009);
			for (uint64_t c : box.canary) {
				if (c != magic) {
					return fail("IVRSystem_009::PollNextEventWithPose overwrote past the 32-byte OpenVR 0.9.12 VREvent_t");
				}
			}
		}
	}
	Mailbox* mailbox = nullptr;
	uint64_t mailbox_handle = 0;
	if (with_mailbox) {
		vr::EVRInitError mailbox_error = vr::VRInitError_None;
		mailbox = static_cast<Mailbox*>(VR_GetGenericInterface("IVRMailbox_001", &mailbox_error));
		if (!mailbox) {
			say("the runtime has no IVRMailbox_001 (error %d)", mailbox_error);
			return fail("no mailbox");
		}
		mailbox->RegisterMailbox("smoke/mailbox", &mailbox_handle);
		mailbox->Send(mailbox_handle, kMailboxAddress, kBeginLoading);
		say("mailbox: sent begin_loading");
	}
	ActionTest actions;
	if (!actions_mode.empty() && !actions.setup(actions_mode)) {
		return fail("the action manifest did not load");
	}

	char text[256] = {};
	vr::ETrackedPropertyError property = vr::TrackedProp_Success;
	system->GetStringTrackedDeviceProperty(vr::k_unTrackedDeviceIndex_Hmd, vr::Prop_ManufacturerName_String, text, sizeof(text), &property);
	say("head: %s (property error %d)", text, property);
	text[0] = 0;
	system->GetStringTrackedDeviceProperty(vr::k_unTrackedDeviceIndex_Hmd, vr::Prop_ModelNumber_String, text, sizeof(text), &property);
	say("head model: %s", text);
	const float reported_hz = system->GetFloatTrackedDeviceProperty(vr::k_unTrackedDeviceIndex_Hmd, vr::Prop_DisplayFrequency_Float, &property);
	say("display frequency %.1f Hz (property error %d)", reported_hz, property);

	uint32_t width = 0, height = 0;
	system->GetRecommendedRenderTargetSize(&width, &height);
	say("recommended render target %ux%u, eye textures of DXGI format %d", width, height, static_cast<int>(texture_format));
	if (width < 256 || height < 256 || width > 8192 || height > 8192) {
		return fail("the recommended render target size is not sane");
	}
	if (scale != 1.0) {
		// A game that renders above or below the recommended size, in even pixels
		width = static_cast<uint32_t>(width * scale / 2.0 + 0.5) * 2;
		height = static_cast<uint32_t>(height * scale / 2.0 + 0.5) * 2;
		say("eye textures at %.3f of the recommended size: %ux%u", scale, width, height);
	}
	// Slots of IVRSystem_022: GetProjectionMatrix 1, GetEyeToHeadTransform 4, GetHiddenAreaMesh 32
	vr::HmdMatrix44_t projection{};
	vr::HmdMatrix34_t eye{};
	vr::HiddenAreaMesh_t mesh{ reinterpret_cast<vr::HmdVector2_t*>(1), 7 };
	msvc_call(system, 1, &projection, vr::Eye_Left, 0.1f, 100.0f);
	msvc_call(system, 4, &eye, vr::Eye_Right);
	msvc_call(system, 32, &mesh, vr::Eye_Left, vr::k_eHiddenAreaMesh_Standard);
	if (!std::isfinite(projection.m[0][0]) || projection.m[0][0] == 0.0f || !finite_pose(eye)) {
		return fail("the projection or the eye transform is not sane");
	}
	say("right eye is %.1f mm from the head's middle, the hidden area has %u triangles", eye.m[0][3] * 1000.0f, mesh.unTriangleCount);
	if (mesh.unTriangleCount != 0 || mesh.pVertexData != nullptr) {
		// The runtime of cranvr has no visibility mask: the answer is the empty mesh
		say("note: the runtime gives a hidden area mesh");
	}
	// The same through the FnTable, whose functions return the struct by value
	vr::EVRInitError table_error = vr::VRInitError_None;
	void** table = static_cast<void**>(VR_GetGenericInterface("FnTable:IVRSystem_022", &table_error));
	if (!table || table_error != vr::VRInitError_None) {
		return fail("no FnTable of IVRSystem");
	}
	// The table lists the functions in the order of the methods: GetEyeToHeadTransform is the fifth
	const auto table_eye_function = reinterpret_cast<vr::HmdMatrix34_t (*)(vr::EVREye)>(table[4]);
	const vr::HmdMatrix34_t table_eye = table_eye_function(vr::Eye_Right);
	if (std::memcmp(&table_eye, &eye, sizeof(eye)) != 0) {
		return fail("the FnTable and the vtable give different eye transforms");
	}

	// The device that a game makes: the first adapter, as the OpenXR runtime's own test does
	IDXGIFactory1* factory = nullptr;
	if (FAILED(CreateDXGIFactory1(__uuidof(IDXGIFactory1), reinterpret_cast<void**>(&factory)))) {
		return fail("CreateDXGIFactory1");
	}
	IDXGIAdapter1* adapter = nullptr;
	HRESULT hr = factory->EnumAdapters1(0, &adapter);
	release(factory);
	if (FAILED(hr)) {
		return fail("EnumAdapters1");
	}
	const D3D_FEATURE_LEVEL levels[] = { D3D_FEATURE_LEVEL_11_0 };
	ID3D11Device* device = nullptr;
	ID3D11DeviceContext* context = nullptr;
	hr = D3D11CreateDevice(adapter, D3D_DRIVER_TYPE_UNKNOWN, nullptr, D3D11_CREATE_DEVICE_BGRA_SUPPORT, levels, 1, D3D11_SDK_VERSION, &device, nullptr, &context);
	release(adapter);
	if (FAILED(hr)) {
		return fail("D3D11CreateDevice");
	}

	// An eye's picture has an upper half and a lower half that differ, so that the host's copy of the picture shows
	// whether the runtime turned it over: the upper half has the eye's color (blue for the left eye, orange for the
	// right), the lower half is nearly black. Each frame the upper 16 rows change, so that each frame differs.
	const bool blue_first = texture_format == DXGI_FORMAT_B8G8R8A8_UNORM || texture_format == DXGI_FORMAT_B8G8R8A8_TYPELESS;
	const auto pixel = [blue_first](uint8_t* out, float r, float g, float b) {
		const auto byte = [](float v) { return static_cast<uint8_t>(std::lround(255.0f * std::min(1.0f, std::max(0.0f, v)))); };
		out[blue_first ? 2 : 0] = byte(r);
		out[1] = byte(g);
		out[blue_first ? 0 : 2] = byte(b);
		out[3] = 255;
	};
	constexpr uint32_t band_rows = 16;
	ID3D11Texture2D* targets[2] = {};
	ID3D11RenderTargetView* views[2] = {};
	for (int i = 0; i < 2; i++) {
		std::vector<uint8_t> picture(static_cast<size_t>(width) * height * 4);
		for (uint32_t y = 0; y < height; y++) {
			for (uint32_t x = 0; x < width; x++) {
				if (y < height / 2) {
					pixel(&picture[(static_cast<size_t>(y) * width + x) * 4], i == 0 ? 0.1f : 0.9f, 0.5f, i == 0 ? 0.9f : 0.1f);
				} else {
					pixel(&picture[(static_cast<size_t>(y) * width + x) * 4], 0.06f, 0.06f, 0.06f);
				}
			}
		}
		D3D11_SUBRESOURCE_DATA initial{ picture.data(), width * 4, 0 };
		D3D11_TEXTURE2D_DESC desc{};
		desc.Width = width;
		desc.Height = height;
		desc.MipLevels = 1;
		desc.ArraySize = 1;
		desc.Format = texture_format;
		desc.SampleDesc.Count = 1;
		desc.Usage = D3D11_USAGE_DEFAULT;
		desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
		D3D11_RENDER_TARGET_VIEW_DESC view_desc{};
		view_desc.Format = view_format;
		view_desc.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE2D;
		if (FAILED(device->CreateTexture2D(&desc, &initial, &targets[i])) || FAILED(device->CreateRenderTargetView(targets[i], &view_desc, &views[i]))) {
			return fail("the render target of an eye");
		}
	}

	GLGame gl;
	if (with_gl) {
		if (const char* problem = gl.setup(width, height)) {
			return fail(problem);
		}
		say("the eyes are drawn with OpenGL into one texture of %ux%u", width * 2, height);
	}
	VulkanGame vulkan;
	if (with_vulkan) {
		if (const char* problem = vulkan.setup(system, compositor, width, height, texture_format == DXGI_FORMAT_B8G8R8A8_UNORM, sample_count)) {
			return fail(problem);
		}
		say("the eyes are drawn with Vulkan into two images of %ux%u, format %d, %u samples", width, height, static_cast<int>(vulkan.format), sample_count);
	}

	// The overlay's picture: a 512x256 texture, orange above and nearly black below
	vr::VROverlayHandle_t overlay_handle = vr::k_ulOverlayHandleInvalid;
	ID3D11Texture2D* overlay_texture = nullptr;
	if (with_overlay) {
		std::vector<uint8_t> picture(512 * 256 * 4);
		for (uint32_t y = 0; y < 256; y++) {
			for (uint32_t x = 0; x < 512; x++) {
				pixel(&picture[(static_cast<size_t>(y) * 512 + x) * 4], y < 128 ? 0.9f : 0.06f, y < 128 ? 0.5f : 0.06f, y < 128 ? 0.1f : 0.06f);
			}
		}
		D3D11_SUBRESOURCE_DATA initial{ picture.data(), 512 * 4, 0 };
		D3D11_TEXTURE2D_DESC desc{};
		desc.Width = 512;
		desc.Height = 256;
		desc.MipLevels = 1;
		desc.ArraySize = 1;
		desc.Format = texture_format;
		desc.SampleDesc.Count = 1;
		desc.Usage = D3D11_USAGE_DEFAULT;
		desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
		vr::IVROverlay* overlays = vr::VROverlay();
		if (!overlays || FAILED(device->CreateTexture2D(&desc, &initial, &overlay_texture))
		    || overlays->CreateOverlay("cranvr.smoke", "cranvr smoke", &overlay_handle) != vr::VROverlayError_None) {
			return fail("the overlay");
		}
		overlays->SetOverlayWidthInMeters(overlay_handle, 1.0f);
		overlays->ShowOverlay(overlay_handle);
		say("an overlay is up");
	}

	using Clock = std::chrono::steady_clock;
	const auto begin = Clock::now();
	uint64_t frames = 0, valid_poses = 0, submit_errors = 0, wait_errors = 0;
	float max_right_trigger = 0.0f, max_left_grip_pulled = 0.0f, a_seen = 0.0f;
	// Once the frames flow the views come from the headset: the eyes sit apart. Read while the host's
	// client is still there, once a second, and keep the last answer that is not the zero of "no views yet".
	float eye_distance = 0.0f;
	Clock::time_point last_eye_read = begin;
	bool left_connected = false, right_connected = false, left_grip_pressed = false, a_pressed = false;
	// The button events of the legacy input: presses and releases of the left grip and of A, as SteamVR sends them
	int grip_events[2] = {}, a_events[2] = {};
	// A game that tells its controllers apart by their serial numbers (Serious Sam VR does) takes two controllers with one
	// number for a single controller: the second stays where it has no pose. The head and the two controllers must differ.
	// They are read once, while both controllers are there.
	char serials[3][64] = {};
	bool serials_read = false;
	// The poses of the two controllers in the array that WaitGetPoses fills, as a game with no action manifest reads
	// them: how often each was valid, from which frame on, how often it was lost, and where it was
	// (the verdict counts the frames up to the last valid head pose: a program that runs longer than the headset's
	// client, as a slow start on a busy Mac makes it, sees the controllers and the head leave in its last seconds)
	uint64_t legacy_valid[2] = {}, legacy_first[2] = {}, legacy_lost[2] = {};
	std::vector<uint8_t> controller_ok[2], head_ok;
	bool legacy_was_valid[2] = {};
	float legacy_x_min[2] = { 1e9f, 1e9f }, legacy_x_max[2] = { -1e9f, -1e9f }, legacy_y[2] = {};
	vr::TrackedDevicePose_t poses[vr::k_unMaxTrackedDeviceCount];
	vr::EVRCompositorError first_error = vr::VRCompositorError_None;
	// Where a frame's time goes, in seconds over the run
	double wait_time = 0, draw_time = 0, submit_time = 0, handoff_time = 0, input_time = 0;
	// The time between two returns of WaitGetPoses, in milliseconds
	std::vector<double> intervals;
	// The frames that took far longer than a period, as (seconds since the start, milliseconds)
	std::vector<std::pair<double, double>> stalls;
	// Frames in each second of the run
	std::vector<unsigned> per_second;
	Clock::time_point last_return{};
	const auto since = [](Clock::time_point& from) {
		const auto now = Clock::now();
		const double spent = std::chrono::duration<double>(now - from).count();
		from = now;
		return spent;
	};

	// The second thread of --threads, from before the first submit to the end of the frame loop
	std::atomic<bool> frames_end{ false };
	std::atomic<uint64_t> thread_calls{ 0 };
	std::thread caller;
	if (with_threads) {
		caller = std::thread([&] {
			vr::TrackedDevicePose_t thread_poses[vr::k_unMaxTrackedDeviceCount];
			while (!frames_end) {
				system->GetDeviceToAbsoluteTrackingPose(vr::TrackingUniverseStanding, 0.0f, thread_poses, vr::k_unMaxTrackedDeviceCount);
				float left_tan = 0, right_tan = 0, top_tan = 0, bottom_tan = 0;
				system->GetProjectionRaw(vr::Eye_Left, &left_tan, &right_tan, &top_tan, &bottom_tan);
				if (!actions_mode.empty()) {
					vr::InputDigitalActionData_t digital{};
					actions.input->GetDigitalActionData(actions.button_a, &digital, sizeof(digital), vr::k_ulInvalidInputValueHandle);
					vr::InputPoseActionData_t pose{};
					actions.input->GetPoseActionDataForNextFrame(actions.hand, vr::TrackingUniverseStanding, &pose, sizeof(pose), actions.left);
				} else if (!no_input) {
					vr::VRControllerState_t state{};
					system->GetControllerState(system->GetTrackedDeviceIndexForControllerRole(vr::TrackedControllerRole_LeftHand), &state, sizeof(state));
				}
				thread_calls += 4;
				SwitchToThread();
			}
		});
		say("a second thread calls OpenVR during the run");
	}

	while (std::chrono::duration<double>(Clock::now() - begin).count() < seconds) {
		Clock::time_point mark = Clock::now();
		const vr::EVRCompositorError wait = compositor->WaitGetPoses(poses, vr::k_unMaxTrackedDeviceCount, nullptr, 0);
		wait_time += since(mark);
		if (last_return != Clock::time_point{}) {
			intervals.push_back(1000.0 * std::chrono::duration<double>(mark - last_return).count());
			if (intervals.back() > 40.0) {
				stalls.emplace_back(std::chrono::duration<double>(mark - begin).count(), intervals.back());
			}
		}
		last_return = mark;
		{
			const size_t second = static_cast<size_t>(std::chrono::duration<double>(mark - begin).count());
			if (per_second.size() <= second) {
				per_second.resize(second + 1, 0);
			}
			per_second[second]++;
		}
		if (wait != vr::VRCompositorError_None) {
			wait_errors++;
			if (first_error == vr::VRCompositorError_None) {
				first_error = wait;
			}
		}
		const bool head_valid = poses[vr::k_unTrackedDeviceIndex_Hmd].bPoseIsValid && poses[vr::k_unTrackedDeviceIndex_Hmd].bDeviceIsConnected
		    && finite_pose(poses[vr::k_unTrackedDeviceIndex_Hmd].mDeviceToAbsoluteTracking);
		head_ok.push_back(head_valid ? 1 : 0);
		if (head_valid) {
			valid_poses++;
		}

		// The two eyes differ, and each frame differs from the one before, so a frame that the
		// host shows is a frame of this program
		const float shade = static_cast<float>(frames % 120) / 120.0f;
		if (with_gl) {
			gl.draw(shade, band_rows);
		}
		if (with_vulkan) {
			vulkan.draw(frames, shade);
		}
		for (int i = 0; i < 2 && !with_gl && !with_vulkan; i++) {
			std::vector<uint8_t> band(static_cast<size_t>(width) * band_rows * 4);
			for (size_t p = 0; p < band.size(); p += 4) {
				pixel(&band[p], i == 0 ? 0.1f : 0.9f, 0.2f + 0.6f * shade, i == 0 ? 0.9f : 0.1f);
			}
			const D3D11_BOX rows{ 0, 0, 0, width, band_rows, 1 };
			context->UpdateSubresource(targets[i], 0, &rows, band.data(), width * 4, 0);
		}
		context->Flush();
		draw_time += since(mark);

		for (int i = 0; i < 2; i++) {
			vr::Texture_t texture{ targets[i], vr::TextureType_DirectX, vr::ColorSpace_Gamma };
			// Earth VR submits its one texture for both eyes, each with its half in the bounds
			const vr::VRTextureBounds_t half{ i == 0 ? 0.0f : 0.5f, 0.0f, i == 0 ? 0.5f : 1.0f, 1.0f };
			if (with_gl) {
				texture = { reinterpret_cast<void*>(static_cast<uintptr_t>(gl.texture)), vr::TextureType_OpenGL, vr::ColorSpace_Gamma };
			}
			vr::VRVulkanTextureData_t vulkan_texture{};
			if (with_vulkan) {
				vulkan_texture = vulkan.texture(i);
				texture = { &vulkan_texture, vr::TextureType_Vulkan, vr::ColorSpace_Gamma };
			}
			const vr::EVRCompositorError submit = compositor->Submit(i == 0 ? vr::Eye_Left : vr::Eye_Right, &texture, with_gl ? &half : nullptr);
			if (submit != vr::VRCompositorError_None) {
				submit_errors++;
				if (first_error == vr::VRCompositorError_None) {
					first_error = submit;
				}
			}
		}
		submit_time += since(mark);
		if (overlay_handle != vr::k_ulOverlayHandleInvalid) {
			vr::Texture_t texture{ overlay_texture, vr::TextureType_DirectX, vr::ColorSpace_Gamma };
			vr::VROverlay()->SetOverlayTexture(overlay_handle, &texture);
		}
		compositor->PostPresentHandoff();
		handoff_time += since(mark);
		frames++;
		if (mailbox && frames == 30) {
			mailbox->Send(mailbox_handle, kMailboxAddress, kShowMessage);
			say("mailbox: sent show_message");
		}
		if (mailbox && frames == 90) {
			mailbox->Send(mailbox_handle, kMailboxAddress, kEndLoading);
			say("mailbox: sent end_loading");
		}
		if (with_skybox && frames == 60) {
			// OpenVR face order: Front, Back, Left, Right, Top, Bottom.
			// Distinct colors (also exercising 2-mip RGBA textures).
			constexpr float kFaceRgb[6][3] = {
				{ 0.05f, 0.90f, 0.10f }, // Front: green
				{ 0.90f, 0.10f, 0.10f }, // Back: red
				{ 0.05f, 0.85f, 0.90f }, // Left: cyan
				{ 0.90f, 0.10f, 0.90f }, // Right: magenta
				{ 0.10f, 0.20f, 0.95f }, // Top: blue
				{ 0.95f, 0.90f, 0.05f }, // Bottom: yellow
			};
			constexpr uint32_t kSkySide = 256;
			ID3D11Texture2D* sky_tex[6] = {};
			vr::Texture_t vr_sky[6] = {};
			for (int f = 0; f < 6; f++) {
				std::vector<uint8_t> mip0(kSkySide * kSkySide * 4);
				std::vector<uint8_t> mip1((kSkySide / 2) * (kSkySide / 2) * 4);
				const auto fill_rgba = [&](std::vector<uint8_t>& buf) {
					for (size_t p = 0; p < buf.size(); p += 4) {
						buf[p + 0] = static_cast<uint8_t>(std::lround(255.0f * kFaceRgb[f][0]));
						buf[p + 1] = static_cast<uint8_t>(std::lround(255.0f * kFaceRgb[f][1]));
						buf[p + 2] = static_cast<uint8_t>(std::lround(255.0f * kFaceRgb[f][2]));
						buf[p + 3] = 255;
					}
				};
				fill_rgba(mip0);
				fill_rgba(mip1);
				D3D11_SUBRESOURCE_DATA init[2] = {
					{ mip0.data(), kSkySide * 4, 0 },
					{ mip1.data(), (kSkySide / 2) * 4, 0 },
				};
				D3D11_TEXTURE2D_DESC sdesc{};
				sdesc.Width = kSkySide;
				sdesc.Height = kSkySide;
				sdesc.MipLevels = 2;
				sdesc.ArraySize = 1;
				sdesc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
				sdesc.SampleDesc.Count = 1;
				sdesc.Usage = D3D11_USAGE_DEFAULT;
				sdesc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
				if (FAILED(device->CreateTexture2D(&sdesc, init, &sky_tex[f]))) {
					for (int j = 0; j < f; j++) {
						release(sky_tex[j]);
					}
					return fail("the skybox face texture");
				}
				vr_sky[f] = { sky_tex[f], vr::TextureType_DirectX, vr::ColorSpace_Gamma };
			}
			const vr::EVRCompositorError sky_err = compositor->SetSkyboxOverride(vr_sky, 6);
			if (sky_err != vr::VRCompositorError_None) {
				for (int f = 0; f < 6; f++) {
					release(sky_tex[f]);
				}
				return fail("SetSkyboxOverride returned an error");
			}
			say("skybox: set 6 faces, stopping submits for 2.0 s");
			Sleep(2000);
			compositor->ClearSkyboxOverride();
			for (int f = 0; f < 6; f++) {
				release(sky_tex[f]);
			}
			say("skybox: cleared, resuming submits");
			last_return = Clock::time_point{};
		}
		if (!actions_mode.empty()) {
			actions.frame(poses);
		}

		// The scripted controllers of cranvr-probe: the legacy state of OpenVR
		const vr::TrackedDeviceIndex_t left = system->GetTrackedDeviceIndexForControllerRole(vr::TrackedControllerRole_LeftHand);
		const vr::TrackedDeviceIndex_t right = system->GetTrackedDeviceIndexForControllerRole(vr::TrackedControllerRole_RightHand);
		left_connected |= left != vr::k_unTrackedDeviceIndexInvalid && poses[left].bDeviceIsConnected && poses[left].bPoseIsValid;
		right_connected |= right != vr::k_unTrackedDeviceIndexInvalid && poses[right].bDeviceIsConnected && poses[right].bPoseIsValid;
		if (!serials_read && left_connected && right_connected && frames > 10) {
			serials_read = true;
			for (vr::TrackedDeviceIndex_t index = 0; index < 3; index++) {
				vr::ETrackedPropertyError error = vr::TrackedProp_Success;
				system->GetStringTrackedDeviceProperty(index, vr::Prop_SerialNumber_String, serials[index], sizeof(serials[index]), &error);
			}
		}
		for (int i = 0; i < 2; i++) {
			const vr::TrackedDeviceIndex_t index = i == 0 ? left : right;
			const bool valid = index != vr::k_unTrackedDeviceIndexInvalid && poses[index].bDeviceIsConnected && poses[index].bPoseIsValid
			    && finite_pose(poses[index].mDeviceToAbsoluteTracking);
			if (legacy_was_valid[i] && !valid) {
				legacy_lost[i]++;
			}
			legacy_was_valid[i] = valid;
			controller_ok[i].push_back(valid ? 1 : 0);
			if (valid) {
				if (legacy_valid[i] == 0) {
					legacy_first[i] = frames;
				}
				legacy_valid[i]++;
				const auto& m = poses[index].mDeviceToAbsoluteTracking.m;
				legacy_x_min[i] = std::min(legacy_x_min[i], m[0][3]);
				legacy_x_max[i] = std::max(legacy_x_max[i], m[0][3]);
				legacy_y[i] = m[1][3];
			}
		}
		if (trace_poses && frames % 36 == 0) {
			for (int i = 0; i < 2; i++) {
				const vr::TrackedDeviceIndex_t index = i == 0 ? left : right;
				if (index == vr::k_unTrackedDeviceIndexInvalid) {
					say("pose of the %s controller: no device", i == 0 ? "left" : "right");
					continue;
				}
				const auto& m = poses[index].mDeviceToAbsoluteTracking.m;
				say("pose of the %s controller (device %u) at frame %llu: %s, connected %d, position (%.3f, %.3f, %.3f), first row (%.3f, %.3f, %.3f), result %d",
				    i == 0 ? "left" : "right", index, static_cast<unsigned long long>(frames), poses[index].bPoseIsValid ? "valid" : "invalid",
				    poses[index].bDeviceIsConnected, m[0][3], m[1][3], m[2][3], m[0][0], m[0][1], m[0][2], static_cast<int>(poses[index].eTrackingResult));
			}
		}
		vr::VRControllerState_t state{};
		if (!no_input && left != vr::k_unTrackedDeviceIndexInvalid && system->GetControllerState(left, &state, sizeof(state))) {
			left_grip_pressed |= (state.ulButtonPressed & vr::ButtonMaskFromId(vr::k_EButton_Grip)) != 0;
			max_left_grip_pulled = std::max(max_left_grip_pulled, state.rAxis[2].x);
		}
		if (!no_input && right != vr::k_unTrackedDeviceIndexInvalid && system->GetControllerState(right, &state, sizeof(state))) {
			max_right_trigger = std::max(max_right_trigger, state.rAxis[1].x);
			a_pressed |= (state.ulButtonPressed & vr::ButtonMaskFromId(vr::k_EButton_A)) != 0;
			a_seen = std::max(a_seen, a_pressed ? 1.0f : 0.0f);
		}

		if (std::chrono::duration<double>(Clock::now() - last_eye_read).count() >= 1.0) {
			last_eye_read = Clock::now();
			vr::HmdMatrix34_t left_eye{}, right_eye{};
			msvc_call(system, 4, &left_eye, vr::Eye_Left);
			msvc_call(system, 4, &right_eye, vr::Eye_Right);
			if (right_eye.m[0][3] - left_eye.m[0][3] != 0.0f) {
				eye_distance = right_eye.m[0][3] - left_eye.m[0][3];
			}
		}

		vr::VREvent_t event;
		while (system->PollNextEvent(&event, sizeof(event))) {
			if (event.eventType == vr::VREvent_Quit) {
				say("the runtime asks the program to quit");
				seconds = 0;
			}
			const bool press = event.eventType == vr::VREvent_ButtonPress, release = event.eventType == vr::VREvent_ButtonUnpress;
			if ((press || release) && event.trackedDeviceIndex == left && event.data.controller.button == vr::k_EButton_Grip) {
				grip_events[press ? 0 : 1]++;
			}
			if ((press || release) && event.trackedDeviceIndex == right && event.data.controller.button == vr::k_EButton_A) {
				a_events[press ? 0 : 1]++;
			}
		}
		input_time += since(mark);
	}

	frames_end = true;
	if (mailbox) {
		mailbox->UnregisterMailbox(mailbox_handle);
	}
	if (caller.joinable()) {
		caller.join();
		say("the second thread made %llu OpenVR calls", static_cast<unsigned long long>(thread_calls.load()));
	}
	const double elapsed = std::chrono::duration<double>(Clock::now() - begin).count();
	say("%llu frames in %.1f s (%.1f per second), %llu valid head poses, %llu wait errors, %llu submit errors (first %d)",
	    static_cast<unsigned long long>(frames), elapsed, static_cast<double>(frames) / elapsed, static_cast<unsigned long long>(valid_poses),
	    static_cast<unsigned long long>(wait_errors), static_cast<unsigned long long>(submit_errors), static_cast<int>(first_error));
	say("per frame: wait %.2f ms, draw %.2f ms, submit %.2f ms, handoff %.2f ms, input %.2f ms", 1000 * wait_time / frames, 1000 * draw_time / frames,
	    1000 * submit_time / frames, 1000 * handoff_time / frames, 1000 * input_time / frames);
	if (intervals.size() > 10) {
		// The refresh rate that the runtime reports: a frame that lasts 1.5 periods or more missed a slot
		const float hz = reported_hz >= 1.0f ? reported_hz : 120.0f;
		const double period = 1000.0 / hz;
		std::vector<double> sorted = intervals;
		std::sort(sorted.begin(), sorted.end());
		const auto percentile = [&](double q) { return sorted[static_cast<size_t>(q * static_cast<double>(sorted.size() - 1))]; };
		size_t slots[4] = {}; // frames that took one, two, three, more periods
		for (const double ms : intervals) {
			slots[std::min<size_t>(3, static_cast<size_t>(std::max(0.0, ms / period - 0.5)))]++;
		}
		const double total = static_cast<double>(intervals.size());
		say("frame intervals at %.1f Hz (period %.2f ms): median %.2f, p90 %.2f, p99 %.2f, max %.2f ms; frames of one period %.1f%%, two %.1f%%, three %.1f%%, more %.1f%%",
		    hz, period, percentile(0.5), percentile(0.9), percentile(0.99), sorted.back(), 100.0 * slots[0] / total, 100.0 * slots[1] / total,
		    100.0 * slots[2] / total, 100.0 * slots[3] / total);
	}
	if (!per_second.empty()) {
		std::string line = "frames in each second:";
		for (const unsigned n : per_second) {
			line += " " + std::to_string(n);
		}
		say("%s", line.c_str());
		// The rate once the start has settled: the second after the third, to the last full second
		if (per_second.size() > 5) {
			unsigned sum = 0;
			for (size_t i = 3; i + 1 < per_second.size(); i++) {
				sum += per_second[i];
			}
			say("after the start (seconds 3 to %llu): %.1f frames per second", static_cast<unsigned long long>(per_second.size() - 2),
			    static_cast<double>(sum) / static_cast<double>(per_second.size() - 4));
		}
	}
	for (size_t i = 0; i < stalls.size() && i < 12; i++) {
		say("a frame took %.0f ms at %.2f s", stalls[i].second, stalls[i].first);
	}
	if (stalls.size() > 12) {
		say("and %llu more frames of more than 40 ms", static_cast<unsigned long long>(stalls.size() - 12));
	}
	say("controllers: left %s, right %s, right trigger up to %.2f, left grip %s (axis up to %.2f), A %s", left_connected ? "tracked" : "missing",
	    right_connected ? "tracked" : "missing", max_right_trigger, left_grip_pressed ? "pressed" : "not pressed", max_left_grip_pulled,
	    a_pressed ? "pressed" : "not pressed");
	say("button events: left grip %d presses and %d releases, A %d presses and %d releases", grip_events[0], grip_events[1], a_events[0], a_events[1]);

	// The frames up to the last valid head pose count for the verdict
	size_t judged = head_ok.size();
	while (judged > 0 && !head_ok[judged - 1]) {
		judged--;
	}
	uint64_t judged_head_valid = 0, judged_valid[2] = {}, judged_frames[2] = {};
	for (size_t f = 0; f < judged; f++) {
		judged_head_valid += head_ok[f];
	}
	for (int i = 0; i < 2; i++) {
		for (size_t f = legacy_first[i] > 0 ? static_cast<size_t>(legacy_first[i]) - 1 : 0; f < judged && f < controller_ok[i].size(); f++) {
			judged_frames[i]++;
			judged_valid[i] += controller_ok[i][f];
		}
	}
	for (int i = 0; i < 2; i++) {
		say("the %s controller's pose in the poses of WaitGetPoses: %llu valid frames of %llu (first at frame %llu, %llu times lost; %llu of %llu frames up to the last valid head pose), x from %.3f to %.3f, y %.3f",
		    i == 0 ? "left" : "right", static_cast<unsigned long long>(legacy_valid[i]), static_cast<unsigned long long>(frames),
		    static_cast<unsigned long long>(legacy_first[i]), static_cast<unsigned long long>(legacy_lost[i]),
		    static_cast<unsigned long long>(judged_valid[i]), static_cast<unsigned long long>(judged_frames[i]), legacy_x_min[i], legacy_x_max[i], legacy_y[i]);
	}

	say("serial numbers: head \"%s\", device 1 \"%s\", device 2 \"%s\"", serials[0], serials[1], serials[2]);
	const bool serials_differ = serials_read && serials[1][0] != '\0' && std::strcmp(serials[1], serials[2]) != 0 && std::strcmp(serials[0], serials[1]) != 0
	    && std::strcmp(serials[0], serials[2]) != 0;

	say("the eyes are %.1f mm apart", eye_distance * 1000.0f);

	for (int i = 0; i < 2; i++) {
		release(views[i]);
		release(targets[i]);
	}
	release(context);
	if (overlay_handle != vr::k_ulOverlayHandleInvalid) {
		vr::VROverlay()->DestroyOverlay(overlay_handle);
	}
	release(overlay_texture);
	release(device);
	vr::VR_Shutdown();
	if (with_gl) {
		gl.close();
	}

	if (frames < 30) {
		return fail("fewer than 30 frames");
	}
	if (wait_errors || submit_errors) {
		return fail("the compositor reported errors");
	}
	if (judged_head_valid < judged * 9 / 10) {
		return fail("the head pose was not valid in 90 percent of the frames");
	}
	if (!serials_differ) {
		return fail("the head and the two controllers do not have serial numbers of their own");
	}
	if (!(eye_distance > 0.03f && eye_distance < 0.09f)) {
		return fail("the eyes are not 3 to 9 cm apart");
	}
	if (expect_hz > 0.0f && std::fabs(reported_hz - expect_hz) > 0.5f) {
		return fail("the display frequency that the runtime reports is not the rate that the host runs at");
	}
	if (!actions_mode.empty()) {
		if (const char* problem = actions.verdict(expect_input)) {
			return fail(problem);
		}
	}
	if (expect_input && actions_mode.empty()) {
		if (!left_connected || !right_connected) {
			return fail("a controller was not tracked");
		}
		if (max_right_trigger < 0.7f || max_right_trigger > 0.8f) {
			return fail("the right trigger did not reach the scripted 0.75");
		}
		if (!left_grip_pressed) {
			return fail("the left grip was never pressed");
		}
		if (!a_pressed) {
			return fail("the A button was never pressed");
		}
		if (grip_events[0] == 0 || grip_events[1] == 0 || a_events[0] == 0 || a_events[1] == 0) {
			return fail("a press of the left grip or of A came without its button events");
		}
		// A game with no action manifest takes its controllers' places from these poses. The probe's left grip stays
		// at x -0.2 and its right grip swings 10 cm to each side of x 0.25, at heights near 1.2 and 1.1 (plus the floor).
		for (int i = 0; i < 2; i++) {
			if (legacy_valid[i] == 0 || judged_valid[i] < judged_frames[i] * 9 / 10) {
				return fail(i == 0 ? "the left controller's pose was not valid in 90 percent of the frames"
				                   : "the right controller's pose was not valid in 90 percent of the frames");
			}
			if (legacy_y[i] < 1.0f || legacy_y[i] > 1.7f) {
				return fail("a controller's pose is not at the height where the probe holds it (the controller lies on the floor)");
			}
		}
		if (std::fabs(legacy_x_min[0] - -0.2f) > 0.1f || legacy_x_max[0] - legacy_x_min[0] > 0.02f) {
			return fail("the left controller's pose is not where the probe holds it");
		}
		if (legacy_x_max[1] - legacy_x_min[1] < 0.15f) {
			return fail("the right controller's pose does not swing as the probe's does");
		}
	}
	say("PASS");
	return 0;
}
