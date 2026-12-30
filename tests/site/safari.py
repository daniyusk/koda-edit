"""Smoke test in native Safari. Enable remote automation before running."""
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Thread

from selenium import webdriver
from selenium.webdriver.common.by import By
from selenium.webdriver.support.ui import WebDriverWait


def check_site(driver, url):
    print("Safari", driver.capabilities["browserVersion"])
    driver.get(url + "/?lang=pt")
    wait = WebDriverWait(driver, 10)

    def element(selector):
        return driver.find_element(By.CSS_SELECTOR, selector)

    wait.until(lambda _: element(".ws-tab.on").text == "config.rs")
    assert "gigante" in driver.title
    element("#idioma").click()
    element("[data-lang=en]").click()
    wait.until(lambda _: element("html").get_attribute("lang") == "en")
    assert "Giant code" in driver.title
    assert element(".ws-close").get_attribute("aria-label") == "Close config.rs"
    assert driver.execute_script("return document.documentElement.scrollWidth <= innerWidth")

    driver.execute_script("""
        const section = document.querySelector('#privacidade');
        scrollTo({ top: section.offsetTop + (section.offsetHeight - innerHeight) * .88,
                   behavior: 'instant' });
    """)
    send = element(".p-review button")
    wait.until(lambda _: send.is_displayed() and not element(".p-review").get_property("inert"))
    assert send.text == "Send"
    assert not element(".p-tells").is_displayed()
    send.click()
    wait.until(lambda _: element(".p-tells").is_displayed())
    element(".nav-end a").click()
    wait.until(lambda _: driver.current_url.endswith("#instalar"))
    assert "cargo run --release --locked" in element(".cmd code").text


if __name__ == "__main__":
    site = Path(__file__).resolve().parents[2] / "site"
    handler = partial(SimpleHTTPRequestHandler, directory=str(site))
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        Thread(target=server.serve_forever, daemon=True).start()
        try:
            with webdriver.Safari() as safari:
                check_site(safari, f"http://127.0.0.1:{server.server_port}")
        finally:
            server.shutdown()
