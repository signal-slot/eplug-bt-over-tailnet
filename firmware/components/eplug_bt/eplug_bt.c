// The Bluetooth LE controller, driven with raw HCI over the VHCI: no host
// stack. The firmware advertises Fastcon commands and listens for the
// plugs' advertisements, which takes six HCI commands in all.
#include "eplug_bt.h"

#include <string.h>

#include "esp_bt.h"
#include "freertos/FreeRTOS.h"
#include "freertos/queue.h"
#include "freertos/semphr.h"

#define H4_COMMAND 0x01
#define H4_EVENT 0x04
#define EVT_COMMAND_COMPLETE 0x0e
#define EVT_COMMAND_STATUS 0x0f
#define EVT_LE_META 0x3e
#define LE_ADVERTISING_REPORT 0x02

static QueueHandle_t reports;
static SemaphoreHandle_t command_done;
static SemaphoreHandle_t command_lock;
static volatile uint16_t pending_opcode;
static volatile int command_status;
static volatile uint32_t dropped;

static int has_fastcon(const uint8_t *ad, uint8_t len)
{
    uint8_t i = 0;
    while (i + 1 < len) {
        uint8_t n = ad[i];
        if (n == 0 || i + 1 + n > len) {
            return 0;
        }
        if (n >= 3 && ad[i + 1] == 0xff && ad[i + 2] == 0xf0 && ad[i + 3] == 0xff) {
            return 1;
        }
        i += 1 + n;
    }
    return 0;
}

// Runs in the controller's task: no blocking here.
static int on_packet(uint8_t *p, uint16_t len)
{
    if (len < 3 || p[0] != H4_EVENT) {
        return 0;
    }
    uint8_t event = p[1];
    if (event == EVT_COMMAND_COMPLETE && len >= 7) {
        uint16_t opcode = p[4] | (p[5] << 8);
        if (opcode == pending_opcode) {
            command_status = p[6];
            xSemaphoreGive(command_done);
        }
    } else if (event == EVT_COMMAND_STATUS && len >= 7) {
        uint16_t opcode = p[5] | (p[6] << 8);
        if (opcode == pending_opcode) {
            command_status = p[3];
            xSemaphoreGive(command_done);
        }
    } else if (event == EVT_LE_META && len >= 14 && p[3] == LE_ADVERTISING_REPORT && p[4] == 1) {
        // subevent, count (1), event type, address type, address[6], length, data, rssi
        uint8_t n = p[13];
        if (n <= 31 && len >= 14 + n + 1 && has_fastcon(p + 14, n)) {
            eplug_bt_report_t r;
            memcpy(r.addr, p + 7, 6);
            r.len = n;
            memcpy(r.data, p + 14, n);
            r.rssi = (int8_t)p[14 + n];
            if (xQueueSend(reports, &r, 0) != pdTRUE) {
                dropped++;
            }
        }
    }
    return 0;
}

static void on_send_available(void)
{
}

static const esp_vhci_host_callback_t callbacks = {
    .notify_host_send_available = on_send_available,
    .notify_host_recv = on_packet,
};

int eplug_bt_command(uint16_t opcode, const uint8_t *params, uint8_t len)
{
    uint8_t packet[4 + 255];
    packet[0] = H4_COMMAND;
    packet[1] = opcode & 0xff;
    packet[2] = opcode >> 8;
    packet[3] = len;
    if (len) {
        memcpy(packet + 4, params, len);
    }
    xSemaphoreTake(command_lock, portMAX_DELAY);
    int status = -1;
    for (int i = 0; i < 100 && !esp_vhci_host_check_send_available(); i++) {
        vTaskDelay(pdMS_TO_TICKS(10));
    }
    if (esp_vhci_host_check_send_available()) {
        xSemaphoreTake(command_done, 0);
        pending_opcode = opcode;
        esp_vhci_host_send_packet(packet, 4 + len);
        if (xSemaphoreTake(command_done, pdMS_TO_TICKS(2000)) == pdTRUE) {
            status = command_status;
        }
        pending_opcode = 0;
    }
    xSemaphoreGive(command_lock);
    return status;
}

int eplug_bt_start(void)
{
    reports = xQueueCreate(16, sizeof(eplug_bt_report_t));
    command_done = xSemaphoreCreateBinary();
    command_lock = xSemaphoreCreateMutex();
    if (!reports || !command_done || !command_lock) {
        return ESP_ERR_NO_MEM;
    }
    esp_bt_controller_config_t config = BT_CONTROLLER_INIT_CONFIG_DEFAULT();
    esp_err_t e = esp_bt_controller_init(&config);
    if (e != ESP_OK) {
        return e;
    }
    e = esp_bt_controller_enable(ESP_BT_MODE_BLE);
    if (e != ESP_OK) {
        return e;
    }
    return esp_vhci_host_register_callback(&callbacks);
}

int eplug_bt_receive(eplug_bt_report_t *out, uint32_t timeout_ms)
{
    return xQueueReceive(reports, out, pdMS_TO_TICKS(timeout_ms)) == pdTRUE;
}

uint32_t eplug_bt_dropped(void)
{
    return dropped;
}
