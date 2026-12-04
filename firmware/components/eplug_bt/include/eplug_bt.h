#pragma once
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* One received advertisement with manufacturer data of company 0xfff0. */
typedef struct {
    uint8_t addr[6]; /* as on the air: least significant byte first */
    int8_t rssi;
    uint8_t len;
    uint8_t data[31]; /* the whole advertising data */
} eplug_bt_report_t;

/* Starts the Bluetooth LE controller. 0, or an esp_err_t. */
int eplug_bt_start(void);
/* Sends an HCI command and waits for its Command Complete event.
   The HCI status (0 is success), or -1 when no answer came. */
int eplug_bt_command(uint16_t opcode, const uint8_t *params, uint8_t len);
/* Takes the next report; 0 when none came within the timeout. */
int eplug_bt_receive(eplug_bt_report_t *out, uint32_t timeout_ms);
/* Reports dropped because nobody took them in time. */
uint32_t eplug_bt_dropped(void);

#ifdef __cplusplus
}
#endif
