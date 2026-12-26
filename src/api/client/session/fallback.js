(() => {
	"use strict"

	// The app adds its callback to this object at a time of its own choosing.
	window.matrixLogin = window.matrixLogin || {}

	const form = document.getElementById("login-form")
	const options = document.getElementById("login-options")
	const status = document.getElementById("login-status")
	const error = document.getElementById("login-error")

	const query = new URLSearchParams(window.location.search)
	const parameters = new URLSearchParams()

	for (const name of ["device_id", "initial_device_display_name", "refresh_token"]) {
		if (query.has(name)) {
			parameters.set(name, query.get(name))
		}
	}

	const page = new URL(window.location.pathname, window.location.origin)

	page.search = parameters

	async function post(credentials) {
		const body = Object.assign(Object.fromEntries(parameters), credentials)

		if (parameters.has("refresh_token")) {
			body.refresh_token = parameters.get("refresh_token") === "true"
		}

		const response = await fetch("/_matrix/client/v3/login", {
			method: "POST",
			headers: { "Content-Type": "application/json" },
			body: JSON.stringify(body),
		})

		const answer = await response.json()

		if (!response.ok) {
			throw new Error(answer.error || "The server refused the sign-in.")
		}

		return answer
	}

	async function signIn(credentials) {
		const prompt = status.textContent

		error.hidden = true
		options.hidden = true
		status.textContent = "Signing in…"

		let answer

		try {
			answer = await post(credentials)
		} catch (failure) {
			error.textContent = failure.message
			error.hidden = false
			options.hidden = false
			status.textContent = prompt
			return
		}

		status.textContent = "You are signed in. You can return to your app."

		if (typeof window.matrixLogin.onLogin === "function") {
			window.matrixLogin.onLogin(answer)
		}
	}

	for (const link of options.querySelectorAll(".sso-options a")) {
		const target = new URL(link.href)

		target.searchParams.set("redirectUrl", page.href)
		link.href = target.href
	}

	if (form) {
		form.addEventListener("submit", (event) => {
			event.preventDefault()

			const user = document.getElementById("login-user").value
			const password = document.getElementById("login-password").value

			signIn({
				type: "m.login.password",
				identifier: { type: "m.id.user", user },
				password,
			})
		})
	}

	if (query.has("loginToken")) {
		// The token is good once, so a reload must not send it again.
		window.history.replaceState(null, "", page.href)
		signIn({ type: "m.login.token", token: query.get("loginToken") })
	}
})()
